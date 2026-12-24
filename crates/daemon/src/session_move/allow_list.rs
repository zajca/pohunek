//! The move allow-list, `move.toml` in the owner's configuration directory.
//!
//! The file is owner-private and read again for every decision, so an edit takes
//! effect without a restart. An absent file admits nobody; a file that cannot be
//! trusted or parsed admits nobody and says why.

// Rust guideline compliant 2026-06-26

use std::path::Path;

use overlay::OverlayId;
use pohunek_platform::filesystem::{LockKind, TrustedDir};
use protocol::{MovePeer, MovePeersResult, MoveSendEntry, SessionMovePolicy};
use serde::{Deserialize, Serialize};

use super::repository;

/// Name of the file below the configuration directory.
pub const MOVE_CONFIG_FILE: &str = "move.toml";

const LOCK_FILE: &str = "move.toml.lock";
const TEMPORARY_FILE: &str = ".move.toml.tmp";
const FILE_MODE: u32 = 0o600;
const DIRECTORY_MODE: u32 = 0o700;
const FORBIDDEN_DIRECTORY_BITS: u32 = 0o022;
/// Largest file the loader reads.
const MAX_FILE_BYTES: usize = 64 * 1024;

/// Why the allow-list could not be read or written. No variant repeats a value
/// of the file.
#[derive(Debug, thiserror::Error)]
pub enum AllowListError {
    /// The file or its directory is unsafe or cannot be accessed.
    #[error("move.toml cannot be trusted or accessed: {0}")]
    Access(String),
    /// The file is not of the schema.
    #[error("move.toml is not valid: {0}")]
    Invalid(String),
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawList {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    send: Vec<RawSend>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    receive: Vec<RawReceive>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSend {
    host_id: String,
    /// `<overlay>:<peer id>`.
    peer: String,
    projects: Vec<String>,
    #[serde(default)]
    session_may_move: SessionMovePolicy,
    #[serde(default)]
    on_lid_close: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prepare: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReceive {
    host_id: String,
    /// `<overlay>:<peer id>`.
    peer: String,
}

/// Reads the allow-list of `config_dir`.
///
/// # Errors
///
/// Returns [`AllowListError`] when the file or its directory is unsafe,
/// unreadable or not of the schema. An absent file or directory is an empty
/// list.
pub fn load(config_dir: &Path) -> Result<MovePeersResult, AllowListError> {
    match std::fs::symlink_metadata(config_dir.join(MOVE_CONFIG_FILE)) {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(MovePeersResult::default());
        }
        Err(error) => return Err(AllowListError::Access(error.kind().to_string())),
    }
    let directory = TrustedDir::open_absolute_owner_safe(config_dir, FORBIDDEN_DIRECTORY_BITS)
        .map_err(|error| access(&error))?;
    let bytes = directory
        .read_file(MOVE_CONFIG_FILE, FILE_MODE, MAX_FILE_BYTES)
        .map_err(|error| access(&error))?;
    let text = String::from_utf8(bytes)
        .map_err(|_not_utf8| AllowListError::Invalid("the file is not UTF-8".to_owned()))?;
    parse(&text)
}

/// Whether `old` and `new` record one host: the same daemon identity, which a
/// new overlay registration keeps, or the same overlay peer, which a
/// reinstalled daemon keeps.
fn same_host(old: &MovePeer, new: &MovePeer) -> bool {
    old.host_id == new.host_id || (old.overlay == new.overlay && old.peer_id == new.peer_id)
}

/// Admits a move target, replacing any entry of the same host. A repository
/// the entry prepares is no longer prepared for any other host.
///
/// # Errors
///
/// Returns [`AllowListError`] when the entry or the file is not valid, or the
/// file cannot be written.
pub fn allow_target(
    config_dir: &Path,
    entry: MoveSendEntry,
) -> Result<MovePeersResult, AllowListError> {
    update(config_dir, |list| {
        list.send
            .retain(|current| !same_host(&current.peer, &entry.peer));
        let prepared: Vec<String> = entry
            .prepare
            .iter()
            .filter_map(|project| repository::identity(project))
            .collect();
        for other in &mut list.send {
            other.prepare.retain(|project| !prepared.contains(project));
        }
        list.send.push(entry);
    })
}

/// Admits a move source.
///
/// # Errors
///
/// As [`allow_target`].
pub fn allow_source(config_dir: &Path, peer: MovePeer) -> Result<MovePeersResult, AllowListError> {
    update(config_dir, |list| {
        list.receive.retain(|current| !same_host(current, &peer));
        list.receive.push(peer);
    })
}

/// Applies `change` to the file under its lock and replaces it atomically.
fn update(
    config_dir: &Path,
    change: impl FnOnce(&mut MovePeersResult),
) -> Result<MovePeersResult, AllowListError> {
    let directory = match TrustedDir::open_absolute_owner_safe(config_dir, FORBIDDEN_DIRECTORY_BITS)
    {
        Ok(directory) => directory,
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
            TrustedDir::open_or_create_absolute(config_dir, DIRECTORY_MODE)
                .map_err(|error| access(&error))?
        }
        Err(error) => return Err(access(&error)),
    };
    let _lock = directory
        .lock_file(LOCK_FILE, FILE_MODE, LockKind::Exclusive)
        .map_err(|error| access(&error))?;
    let mut list = load(config_dir)?;
    change(&mut list);
    let text = render(&list)?;
    // What is about to be written must load, so a bad entry never reaches disk,
    // and the answer is the list as it loads.
    let list = parse(&text)?;
    let text = render(&list)?;
    directory
        .replace_file(MOVE_CONFIG_FILE, TEMPORARY_FILE, text.as_bytes(), FILE_MODE)
        .map_err(|error| AllowListError::Access(error.to_string()))?;
    Ok(list)
}

fn parse(text: &str) -> Result<MovePeersResult, AllowListError> {
    // Parser messages can quote file values, so only the line survives.
    let raw: RawList = toml_edit::de::from_str(text).map_err(|error| {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map(|prefix| prefix.matches('\n').count() + 1);
        AllowListError::Invalid(line.map_or_else(
            || "syntax, unknown key or wrong type".to_owned(),
            |line| format!("syntax, unknown key or wrong type at line {line}"),
        ))
    })?;
    let mut list = MovePeersResult::default();
    for entry in raw.send {
        let peer = peer_of(entry.host_id, &entry.peer)?;
        if list.send.iter().any(|current| current.peer == peer) {
            return Err(AllowListError::Invalid(
                "a send entry is repeated".to_owned(),
            ));
        }
        // A project that names no repository identity would never match.
        let projects = entry
            .projects
            .iter()
            .map(|project| repository::identity(project))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| AllowListError::Invalid("a project names no repository".to_owned()))?;
        let prepare = entry
            .prepare
            .iter()
            .map(|project| repository::identity(project))
            .collect::<Option<Vec<_>>>()
            .filter(|prepare| prepare.iter().all(|project| projects.contains(project)))
            .ok_or_else(|| {
                AllowListError::Invalid(
                    "a prepared repository is not among the entry's projects".to_owned(),
                )
            })?;
        if list.send.iter().any(|other| {
            other
                .prepare
                .iter()
                .any(|project| prepare.contains(project))
        }) {
            return Err(AllowListError::Invalid(
                "a repository is prepared for two hosts".to_owned(),
            ));
        }
        list.send.push(MoveSendEntry {
            peer,
            projects,
            session_may_move: entry.session_may_move,
            on_lid_close: entry.on_lid_close,
            prepare,
        });
    }
    for entry in raw.receive {
        let peer = peer_of(entry.host_id, &entry.peer)?;
        if list.receive.contains(&peer) {
            return Err(AllowListError::Invalid(
                "a receive entry is repeated".to_owned(),
            ));
        }
        list.receive.push(peer);
    }
    Ok(list)
}

fn peer_of(host_id: String, peer: &str) -> Result<MovePeer, AllowListError> {
    let invalid = |what: &str| AllowListError::Invalid(what.to_owned());
    if host_id.is_empty() {
        return Err(invalid("a host_id is empty"));
    }
    let (overlay, peer_id) = peer
        .split_once(':')
        .ok_or_else(|| invalid("a peer is not <overlay>:<peer id>"))?;
    OverlayId::new(overlay).map_err(|_error| invalid("a peer names no valid overlay"))?;
    if peer_id.is_empty() {
        return Err(invalid("a peer has no peer id"));
    }
    Ok(MovePeer {
        host_id,
        overlay: overlay.to_owned(),
        peer_id: peer_id.to_owned(),
    })
}

fn render(list: &MovePeersResult) -> Result<String, AllowListError> {
    let joined = |peer: &MovePeer| format!("{}:{}", peer.overlay, peer.peer_id);
    let raw = RawList {
        send: list
            .send
            .iter()
            .map(|entry| RawSend {
                host_id: entry.peer.host_id.clone(),
                peer: joined(&entry.peer),
                projects: entry.projects.clone(),
                session_may_move: entry.session_may_move,
                on_lid_close: entry.on_lid_close,
                prepare: entry.prepare.clone(),
            })
            .collect(),
        receive: list
            .receive
            .iter()
            .map(|peer| RawReceive {
                host_id: peer.host_id.clone(),
                peer: joined(peer),
            })
            .collect(),
    };
    toml::to_string(&raw).map_err(|_error| AllowListError::Invalid("cannot encode".to_owned()))
}

fn access(error: &pohunek_platform::filesystem::FsError) -> AllowListError {
    AllowListError::Access(error.to_string())
}
