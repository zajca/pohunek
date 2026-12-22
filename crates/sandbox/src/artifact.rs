//! Checking that a host file has its expected content.
//!
//! Setup hashes every file and records its stamp. A launch compares the stamp
//! of the file it opened; any difference leads to a full check, and a wrong
//! digest refuses. This protects against damage and mistakes, not against
//! programs that run as the owner.

use std::fmt::Write as _;
use std::fs::Metadata;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::jail::OpenedFile;
use crate::{Artifact, Digest, SandboxError};

/// Read buffer of a full check.
const READ_BYTES: usize = 1024 * 1024;

/// What the file system says identifies an unchanged file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    /// The digest the file had when the stamp was taken.
    sha256: Digest,
}

impl Stamp {
    /// The digest the file had when the stamp was taken.
    pub(crate) fn sha256(&self) -> &Digest {
        &self.sha256
    }

    fn of(metadata: &Metadata, sha256: Digest) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            sha256,
        }
    }
}

/// Opens `artifact` and requires its digest, hashing it only when `recorded`
/// is not the stamp of the opened file.
///
/// Returns the opened file, which is what was checked, and its stamp.
///
/// # Errors
///
/// Returns [`SandboxError::Unavailable`] for another content and
/// [`SandboxError::Io`] when the file cannot be read.
pub fn verify(
    artifact: &Artifact,
    recorded: Option<&Stamp>,
) -> Result<(Arc<OpenedFile>, Stamp), SandboxError> {
    let failed = |source| io_error(&artifact.path, source);
    let opened = OpenedFile::open(&artifact.path).map_err(|source| {
        if source.kind() == io::ErrorKind::NotFound {
            SandboxError::Unavailable {
                what: format!("{} is absent", artifact.path.display()),
                remedy: "Install the file and set the sandbox up again".to_owned(),
            }
        } else {
            failed(source)
        }
    })?;
    let metadata = opened.file().metadata().map_err(failed)?;
    if !metadata.is_file() {
        return Err(failed(io::Error::other("not a regular file")));
    }
    let stamp = Stamp::of(&metadata, artifact.sha256.clone());
    if recorded != Some(&stamp) && digest_of(&opened).map_err(failed)? != artifact.sha256 {
        return Err(SandboxError::Unavailable {
            what: format!(
                "{} does not have the expected SHA-256",
                artifact.path.display()
            ),
            remedy: "Replace it with the released file and set the sandbox up again".to_owned(),
        });
    }
    Ok((Arc::new(opened), stamp))
}

fn digest_of(opened: &OpenedFile) -> io::Result<Digest> {
    let mut hash = Sha256::new();
    let mut reader = opened.file();
    let mut buffer = vec![0; READ_BYTES];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    let mut hexadecimal = String::new();
    for byte in hash.finalize() {
        write!(hexadecimal, "{byte:02x}").map_err(io::Error::other)?;
    }
    Digest::new(hexadecimal).map_err(io::Error::other)
}

pub(crate) fn io_error(path: &Path, source: io::Error) -> SandboxError {
    SandboxError::Io {
        path: path.to_path_buf(),
        source,
    }
}
