//! Owner-private directories that hold the parts of a move.
//!
//! One directory per move below the staging root. A part is received into
//! `<name>.partial` and renamed to `<name>` once its size and digest match.
//! The limits come from `service.toml` `[move]`.

// Rust guideline compliant 2026-12-22

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use pohunek_platform::filesystem::TrustedDir;
use pohunek_service_config::MoveLimits;

use super::{hash_reader, sha256_hex, validate_id, ContentError, Manifest};

/// Name of the bundle part.
pub const BUNDLE_PART: &str = "bundle";
/// Suffix of a part that is not complete.
const PARTIAL_SUFFIX: &str = ".partial";
/// Mode of the staging directories.
const DIRECTORY_MODE: u32 = 0o700;
/// Mode of a part.
const PART_MODE: u32 = 0o600;

/// The staging root.
#[derive(Debug, Clone)]
pub struct Staging {
    root: PathBuf,
    limits: MoveLimits,
}

/// The directory of one move.
#[derive(Debug, Clone)]
pub struct Area {
    staging: Staging,
    path: PathBuf,
}

/// How much of a part is here, for a resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// Bytes received.
    pub len: u64,
    /// SHA-256 of those bytes.
    pub sha256: String,
    /// Whether the part is complete and verified.
    pub complete: bool,
}

/// An open part; [`PartWriter::finish`] verifies it.
#[derive(Debug)]
pub struct PartWriter {
    file: File,
    partial: PathBuf,
    complete: PathBuf,
    size: u64,
    sha256: String,
    written: u64,
}

fn over_limit(what: &str) -> ContentError {
    ContentError::refused("limit_exceeded", format!("{what} is above its limit"))
}

fn check_part_name(name: &str) -> Result<(), ContentError> {
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if plain {
        Ok(())
    } else {
        Err(ContentError::refused("unsafe_path", "invalid part name"))
    }
}

/// Total size of the regular files below `path`, links not followed, and the
/// newest modification time.
fn measure(path: &Path) -> std::io::Result<(u64, SystemTime)> {
    // Parts are renamed and scratch directories removed while this walks: what
    // vanished holds nothing.
    let gone = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::NotFound => Ok((0, SystemTime::UNIX_EPOCH)),
        _ => Err(error),
    };
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => return gone(error),
    };
    let mut newest = metadata.modified()?;
    if !metadata.is_dir() {
        return Ok((metadata.len(), newest));
    }
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return gone(error),
    };
    let mut total = 0_u64;
    for entry in entries {
        let (size, modified) = measure(&entry?.path())?;
        total = total.saturating_add(size);
        newest = newest.max(modified);
    }
    Ok((total, newest))
}

/// Whether the entry `name` of the move data holds an archived conversation.
fn is_put_away(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with("archive-") || name.starts_with("expired-")
}

/// Bytes the moves below the staging root `root` hold or have announced, the
/// move `move_id` aside. An absent root holds none. A conversation put away
/// after a departure was moved there, not staged, and does not count.
pub(crate) fn claimed_elsewhere(root: &Path, move_id: &str) -> std::io::Result<u64> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut claimed = 0_u64;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if name == move_id || is_put_away(&name) {
            continue;
        }
        let (held, _) = measure(&entry.path())?;
        let announced = std::fs::read(entry.path().join("manifest"))
            .ok()
            .and_then(|bytes| {
                let manifest = Manifest::decode(&bytes, &sha256_hex(&bytes)).ok()?;
                Some(manifest.parts_size().saturating_add(bytes.len() as u64))
            })
            .unwrap_or(0);
        claimed = claimed.saturating_add(held.max(announced));
    }
    Ok(claimed)
}

impl Staging {
    /// Opens or creates the owner-private root.
    ///
    /// # Errors
    ///
    /// `unsafe_path` when the root exists and is not an owner-private
    /// directory.
    pub fn open(root: &Path, limits: MoveLimits) -> Result<Self, ContentError> {
        TrustedDir::open_or_create_absolute(root, DIRECTORY_MODE)
            .map_err(|error| ContentError::refused("unsafe_path", error.to_string()))?;
        Ok(Self {
            root: root.to_path_buf(),
            limits,
        })
    }

    /// Opens or creates the directory of `move_id`.
    ///
    /// # Errors
    ///
    /// `invalid_id`, or `unsafe_path` for a directory that is not private.
    pub fn area(&self, move_id: &str) -> Result<Area, ContentError> {
        validate_id(move_id, "move id")?;
        let path = self.root.join(move_id);
        TrustedDir::open_or_create_absolute(&path, DIRECTORY_MODE)
            .map_err(|error| ContentError::refused("unsafe_path", error.to_string()))?;
        Ok(Area {
            staging: self.clone(),
            path,
        })
    }

    /// Refuses a move of `size` bytes that passes the limit of one move, or
    /// leaves too little beside what the other moves hold or have announced.
    ///
    /// # Errors
    ///
    /// `limit_exceeded` or an I/O failure.
    pub(crate) fn check_claim(&self, move_id: &str, size: u64) -> Result<(), ContentError> {
        if size > self.limits.max_move_bytes {
            return Err(over_limit("the move"));
        }
        let claimed = claimed_elsewhere(&self.root, move_id)
            .map_err(ContentError::io("measure the staging area"))?;
        if claimed.saturating_add(size) > self.limits.max_staging_bytes {
            return Err(over_limit("the staging area"));
        }
        Ok(())
    }

    /// Removes every move directory that has not changed for the configured
    /// age and that `keep` does not claim. Returns the removed move ids.
    ///
    /// # Errors
    ///
    /// An I/O failure.
    pub fn expire(
        &self,
        now: SystemTime,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<String>, ContentError> {
        let mut removed = Vec::new();
        let entries =
            std::fs::read_dir(&self.root).map_err(ContentError::io("list the staging root"))?;
        for entry in entries {
            let entry = entry.map_err(ContentError::io("list the staging root"))?;
            let Ok(move_id) = entry.file_name().into_string() else {
                continue;
            };
            if keep(&move_id) || validate_id(&move_id, "move id").is_err() {
                continue;
            }
            let (_, newest) =
                measure(&entry.path()).map_err(ContentError::io("inspect a staged move"))?;
            let old = now
                .duration_since(newest)
                .is_ok_and(|age| age > self.limits.max_age);
            if old {
                std::fs::remove_dir_all(entry.path())
                    .map_err(ContentError::io("remove a staged move"))?;
                removed.push(move_id);
            }
        }
        Ok(removed)
    }
}

impl Area {
    /// The directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the move's directory.
    ///
    /// # Errors
    ///
    /// An I/O failure.
    pub fn remove(self) -> Result<(), ContentError> {
        std::fs::remove_dir_all(&self.path).map_err(ContentError::io("remove a staged move"))
    }

    /// The path of the complete part `name`, whose size and digest match.
    ///
    /// # Errors
    ///
    /// `missing_part`, or `digest_mismatch` for a part that was altered.
    pub fn part(&self, name: &str, size: u64, sha256: &str) -> Result<PathBuf, ContentError> {
        check_part_name(name)?;
        let path = self.path.join(name);
        let file = File::open(&path).map_err(|_missing| {
            ContentError::refused("missing_part", format!("part {name} is not staged"))
        })?;
        let (actual_size, actual) =
            hash_reader(file).map_err(ContentError::io("hash a staged part"))?;
        if actual_size != size || actual != sha256 {
            return Err(ContentError::refused(
                "digest_mismatch",
                format!("part {name} does not match its digest"),
            ));
        }
        Ok(path)
    }

    /// What of part `name` is here.
    ///
    /// # Errors
    ///
    /// An I/O failure.
    pub fn received(&self, name: &str) -> Result<Option<Received>, ContentError> {
        check_part_name(name)?;
        for (path, complete) in [
            (self.path.join(name), true),
            (self.path.join(format!("{name}{PARTIAL_SUFFIX}")), false),
        ] {
            match File::open(&path) {
                Ok(file) => {
                    let (len, sha256) =
                        hash_reader(file).map_err(ContentError::io("hash a staged part"))?;
                    return Ok(Some(Received {
                        len,
                        sha256,
                        complete,
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(ContentError::io("open a staged part")(error)),
            }
        }
        Ok(None)
    }

    /// Opens part `name` of `size` bytes and digest `sha256` for writing from
    /// `offset`, which needs `prefix_sha256` to be the digest of the bytes
    /// already here.
    ///
    /// # Errors
    ///
    /// `limit_exceeded` before anything is written, `resume_mismatch` when
    /// the prefix differs.
    pub fn writer(
        &self,
        name: &str,
        size: u64,
        sha256: &str,
        offset: u64,
        prefix_sha256: Option<&str>,
    ) -> Result<PartWriter, ContentError> {
        check_part_name(name)?;
        let complete = self.path.join(name);
        let partial = self.path.join(format!("{name}{PARTIAL_SUFFIX}"));
        self.check_limits(&[&complete, &partial], size)?;
        let mismatch = || {
            ContentError::refused(
                "resume_mismatch",
                format!("the bytes of part {name} already here differ"),
            )
        };
        if offset == 0 {
            match std::fs::remove_file(&partial) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(ContentError::io("replace a partial part")(error)),
            }
            // Exclusive creation never follows a link; the directory is private.
            let file = File::options()
                .write(true)
                .create_new(true)
                .mode(PART_MODE)
                .open(&partial)
                .map_err(ContentError::io("create a staged part"))?;
            return Ok(PartWriter {
                file,
                partial,
                complete,
                size,
                sha256: sha256.to_owned(),
                written: 0,
            });
        }
        if offset > size {
            return Err(mismatch());
        }
        let prefix = File::open(&partial).map_err(|_missing| mismatch())?;
        let (len, actual) =
            hash_reader(prefix.take(offset)).map_err(ContentError::io("hash a partial part"))?;
        if len != offset || Some(actual.as_str()) != prefix_sha256 {
            return Err(mismatch());
        }
        let file = File::options()
            .append(true)
            .open(&partial)
            .and_then(|file| file.set_len(offset).map(|()| file))
            .map_err(ContentError::io("resume a partial part"))?;
        Ok(PartWriter {
            file,
            partial,
            complete,
            size,
            sha256: sha256.to_owned(),
            written: offset,
        })
    }

    /// Stores the file at `source`, which the caller produced, as part
    /// `name`.
    ///
    /// # Errors
    ///
    /// `limit_exceeded` or an I/O failure.
    pub(super) fn adopt(&self, name: &str, source: &Path, size: u64) -> Result<(), ContentError> {
        check_part_name(name)?;
        let complete = self.path.join(name);
        self.check_limits(&[&complete, source], size)?;
        std::fs::set_permissions(
            source,
            std::os::unix::fs::PermissionsExt::from_mode(PART_MODE),
        )
        .and_then(|()| std::fs::rename(source, &complete))
        .map_err(ContentError::io("store a staged part"))
    }

    /// Refuses a part of `size` bytes that would pass a limit; `replaced`
    /// files do not count, the part takes their place.
    fn check_limits(&self, replaced: &[&Path], size: u64) -> Result<(), ContentError> {
        let limits = &self.staging.limits;
        if size > limits.max_part_bytes {
            return Err(over_limit("the part"));
        }
        let replaced: u64 = replaced
            .iter()
            .filter_map(|path| std::fs::metadata(path).ok())
            .map(|metadata| metadata.len())
            .sum();
        for (directory, limit, what) in [
            (&self.path, limits.max_move_bytes, "the move"),
            (
                &self.staging.root,
                limits.max_staging_bytes,
                "the staging area",
            ),
        ] {
            let (used, _) =
                measure(directory).map_err(ContentError::io("measure the staging area"))?;
            if used.saturating_sub(replaced).saturating_add(size) > limit {
                return Err(over_limit(what));
            }
        }
        Ok(())
    }
}

impl PartWriter {
    /// Appends `chunk`.
    ///
    /// # Errors
    ///
    /// `limit_exceeded` once the part passes its declared size.
    pub fn write(&mut self, chunk: &[u8]) -> Result<(), ContentError> {
        let written = self.written.saturating_add(chunk.len() as u64);
        if written > self.size {
            return Err(over_limit("the part's declared size"));
        }
        self.file
            .write_all(chunk)
            .map_err(ContentError::io("write a staged part"))?;
        self.written = written;
        Ok(())
    }

    /// Verifies size and digest and completes the part.
    ///
    /// A part that is short stays for a resume; one with a wrong digest is
    /// removed.
    ///
    /// # Errors
    ///
    /// `incomplete_part` or `digest_mismatch`.
    pub fn finish(self) -> Result<(), ContentError> {
        if self.written < self.size {
            return Err(ContentError::refused(
                "incomplete_part",
                "the part ended before its declared size",
            ));
        }
        self.file
            .sync_all()
            .map_err(ContentError::io("flush a staged part"))?;
        let (_, actual) = File::open(&self.partial)
            .and_then(hash_reader)
            .map_err(ContentError::io("hash a staged part"))?;
        if actual != self.sha256 {
            std::fs::remove_file(&self.partial)
                .map_err(ContentError::io("remove a broken part"))?;
            return Err(ContentError::refused(
                "digest_mismatch",
                "the part does not match its digest",
            ));
        }
        std::fs::rename(&self.partial, &self.complete)
            .map_err(ContentError::io("complete a staged part"))
    }
}
