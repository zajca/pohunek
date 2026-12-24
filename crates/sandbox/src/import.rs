//! What leaves a guest, and how it is taken in.
//!
//! A guest writes a transfer: a short header and a git pack. The host copies
//! its bytes without reading them. Only the import jail parses them
//! ([`worker`]), and the host reads that jail's bounded answer.

// Rust guideline compliant 2026-12-23

mod git;
mod host;
mod measure;
pub mod stream;
pub mod worker;

pub use git::GitProgram;
pub use host::{import, Request};

use std::io::{self, BufRead, Read as _, Write};

use serde::{Deserialize, Serialize};

/// The first line of a transfer.
/// What the name of a left-out folder ends with when it lay in the memory of
/// the guest, which ends with the machine: no later run finds it.
pub const GONE_WITH_MEMORY: &str = " (gone with the memory of the machine)";
const MAGIC: &str = "pohunek-export 1";
/// Longest header line of a transfer.
const MAX_HEADER_BYTES: u64 = 64 * 1024;
/// File of a spool directory that holds the new commits.
pub const COMMITS: &str = "commits";
/// File of a spool directory that holds the snapshot of the working tree.
pub const SNAPSHOT: &str = "snapshot";
/// The answer of the import jail, in its output directory.
pub const ANSWER: &str = "answer.json";
/// Longest answer the host reads.
pub const MAX_ANSWER_BYTES: u64 = 256 * 1024;
/// Longest reason or left-out folder an answer carries.
const MAX_TEXT_BYTES: usize = 4096;
/// Most left-out folders an answer names.
const MAX_LEFT_OUT: usize = 256;

/// What a transfer says about itself. The guest writes it: a claim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    /// The commit that leaves, or `None` when there is nothing new.
    pub tip: Option<String>,
    /// Folders left out because they hold a repository of their own, each the
    /// bytes of its path in hex.
    #[serde(default)]
    pub left_out: Vec<String>,
    /// How many more were left out than are named.
    #[serde(default)]
    pub left_out_omitted: u32,
    /// The guest holds commits this export does not carry, on another branch
    /// or in a stash.
    #[serde(default)]
    pub unexported_refs: bool,
    /// Why there is no snapshot although one was due.
    #[serde(default)]
    pub failure: Option<String>,
}

impl Header {
    /// Writes the header that the pack follows.
    ///
    /// # Errors
    ///
    /// Returns the error of the stream, or `InvalidInput` for a too long header.
    pub fn write(&self, to: &mut impl Write) -> io::Result<()> {
        let header = serde_json::to_string(self)?;
        if u64::try_from(header.len()).map_or(true, |length| length >= MAX_HEADER_BYTES) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the export header is too long",
            ));
        }
        write!(to, "{MAGIC}\n{header}\n")
    }

    /// Reads a header, leaving `from` at the first byte of the pack.
    ///
    /// # Errors
    ///
    /// Returns `InvalidData` for anything but a header of this version.
    pub fn read(from: &mut impl BufRead) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "not an export");
        let mut line = |limit: u64| -> io::Result<String> {
            let mut text = String::new();
            from.by_ref().take(limit).read_line(&mut text)?;
            text.pop()
                .filter(|end| *end == '\n')
                .map(|_end| text)
                .ok_or_else(invalid)
        };
        if line(MAX_HEADER_BYTES)? != MAGIC {
            return Err(invalid());
        }
        serde_json::from_str(&line(MAX_HEADER_BYTES)?).map_err(|_unread| invalid())
    }
}

/// How much an export may hold, and how long its import may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Bytes of one transfer.
    pub transfer_bytes: u64,
    /// Objects of one pack.
    pub objects: u32,
    /// Bytes the objects of one pack take unpacked.
    pub unpacked_bytes: u64,
    /// Address space of each process of the jail.
    pub memory_bytes: u64,
    /// Processor time of each process of the jail, in seconds.
    pub processor_seconds: u64,
    /// Time the whole import may take, in seconds.
    pub wall_seconds: u64,
    /// Files and folders a commit's tree may hold beyond those of the base
    /// commit's tree. A few objects can name one another so often that they
    /// expand to more paths than a host can list.
    pub paths: u64,
}

/// The first byte of an export a guest makes once its program ended.
pub const EXPORT_FINAL: u8 = b'F';
/// The first byte of an export the host asked for while the program ran.
pub const EXPORT_LIVE: u8 = b'L';

/// How long a guest has for its export, and the host to store it.
pub const EXPORT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

/// The limits of every import.
pub const LIMITS: Limits = Limits {
    transfer_bytes: 512 * 1024 * 1024,
    objects: 500_000,
    unpacked_bytes: 2 * 1024 * 1024 * 1024,
    memory_bytes: 2 * 1024 * 1024 * 1024,
    processor_seconds: 120,
    wall_seconds: 300,
    paths: 1_000_000,
};

/// What the jail made of one transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum Verdict {
    /// The guest sent no such transfer.
    Absent,
    /// There is nothing new in it.
    Unchanged,
    /// The guest could not make it.
    Failed {
        /// Why, as the guest says.
        reason: String,
    },
    /// Its objects are in a new pack in the output directory.
    Accepted {
        /// The commit that names them.
        tip: String,
        /// Name of the pack and its index, without extension.
        pack: String,
    },
    /// The host takes nothing of it.
    Refused {
        /// Why.
        reason: String,
    },
}

/// The jail's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    /// The new commits.
    pub commits: Verdict,
    /// The snapshot of the working tree.
    pub snapshot: Verdict,
    /// As the guest says in [`Header::left_out`].
    #[serde(default)]
    pub left_out: Vec<String>,
    /// As the guest says in [`Header::left_out_omitted`].
    #[serde(default)]
    pub left_out_omitted: u32,
    /// As the guest says in [`Header::unexported_refs`].
    #[serde(default)]
    pub unexported_refs: bool,
}

/// Whether `text` is a full object id in the form git prints.
#[must_use]
pub fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
