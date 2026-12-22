//! File access that cannot leave a root directory.
//!
//! Every path below a [`Root`] is opened one component at a time from a
//! directory descriptor without following links, so neither `..`, an absolute
//! path nor a link planted below the root reaches anything outside it. The
//! root itself is configuration and may be a link.

// Rust guideline compliant 2026-12-22

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;

use super::ContentError;

/// Mode of a directory created below a root.
const DIRECTORY_MODE: u32 = 0o700;

/// What a path below a root names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    File { executable: bool },
    Link,
    Directory,
    Other,
}

/// The plain components of a relative path.
///
/// # Errors
///
/// `unsafe_path` for an empty or absolute path, or one with an empty, `.` or
/// `..` component or a NUL byte.
pub(super) fn components(path: &[u8]) -> Result<Vec<&OsStr>, ContentError> {
    let parts: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
    let plain = !path.contains(&0)
        && parts
            .iter()
            .all(|part| !part.is_empty() && *part != b"." && *part != b"..");
    if !plain {
        return Err(ContentError::refused(
            "unsafe_path",
            String::from_utf8_lossy(path),
        ));
    }
    Ok(parts.into_iter().map(OsStr::from_bytes).collect())
}

fn errno(action: &'static str) -> impl FnOnce(Errno) -> ContentError {
    move |error| ContentError::Io {
        action,
        source: error.into(),
    }
}

/// The permission bits `mode`, whose native width differs between systems.
fn mode_of(mode: u32) -> Mode {
    #[cfg(target_os = "linux")]
    let native = mode;
    #[cfg(not(target_os = "linux"))]
    let native = u16::try_from(mode & 0o7777).unwrap_or_default();
    Mode::from_bits_truncate(native)
}

/// An open root directory.
#[derive(Debug)]
pub(super) struct Root(OwnedFd);

impl Root {
    pub(super) fn open(path: &Path) -> Result<Self, ContentError> {
        fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(Self)
        .map_err(errno("open a root directory"))
    }

    /// Opens the directory `parts` names below the root.
    ///
    /// Returns `None` when a component is missing and `create` is not set.
    /// Directories this call creates are appended to `created`, parents first.
    fn directory(
        &self,
        parts: &[&OsStr],
        create: bool,
        created: &mut Vec<Vec<u8>>,
    ) -> Result<Option<OwnedFd>, ContentError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut current = rustix::io::fcntl_dupfd_cloexec(&self.0, 0)
            .map_err(errno("duplicate a directory descriptor"))?;
        let mut walked: Vec<u8> = Vec::new();
        for part in parts {
            if !walked.is_empty() {
                walked.push(b'/');
            }
            walked.extend_from_slice(part.as_bytes());
            let next = match fs::openat(&current, *part, flags, Mode::empty()) {
                Ok(next) => next,
                Err(Errno::NOENT) if create => {
                    fs::mkdirat(&current, *part, mode_of(DIRECTORY_MODE))
                        .map_err(errno("create a directory"))?;
                    created.push(walked.clone());
                    fs::openat(&current, *part, flags, Mode::empty())
                        .map_err(errno("open a created directory"))?
                }
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    return Err(ContentError::refused(
                        "unsafe_path",
                        format!(
                            "{} is a link or not a directory",
                            String::from_utf8_lossy(&walked)
                        ),
                    ))
                }
                Err(error) => return Err(errno("open a directory")(error)),
            };
            current = next;
        }
        Ok(Some(current))
    }

    fn parent<'a>(
        &self,
        path: &'a [u8],
        create: bool,
        created: &mut Vec<Vec<u8>>,
    ) -> Result<Option<(OwnedFd, &'a OsStr)>, ContentError> {
        let mut parts = components(path)?;
        // `components` never returns an empty list.
        let name = parts.pop().unwrap_or_default();
        Ok(self
            .directory(&parts, create, created)?
            .map(|directory| (directory, name)))
    }

    /// What `path` names; `None` when it does not exist or a parent of it is
    /// not a directory, links included.
    pub(super) fn kind(&self, path: &[u8]) -> Result<Option<Kind>, ContentError> {
        let found = match self.parent(path, false, &mut Vec::new()) {
            Ok(found) => found,
            Err(error) if error.refusal_code() == Some("unsafe_path") => {
                components(path)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let Some((directory, name)) = found else {
            return Ok(None);
        };
        match fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => Kind::File {
                    executable: stat.st_mode & 0o111 != 0,
                },
                FileType::Symlink => Kind::Link,
                FileType::Directory => Kind::Directory,
                _ => Kind::Other,
            })),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(errno("inspect a file")(error)),
        }
    }

    /// Opens the regular file `path` names for reading.
    pub(super) fn open_file(&self, path: &[u8]) -> Result<File, ContentError> {
        let missing = || ContentError::refused("missing_file", String::from_utf8_lossy(path));
        let (directory, name) = self
            .parent(path, false, &mut Vec::new())?
            .ok_or_else(missing)?;
        let descriptor = fs::openat(
            &directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| match error {
            Errno::NOENT => missing(),
            Errno::LOOP => {
                ContentError::refused("unsafe_path", String::from_utf8_lossy(path).into_owned())
            }
            other => errno("open a file")(other),
        })?;
        let file = File::from(descriptor);
        let metadata = file
            .metadata()
            .map_err(ContentError::io("inspect a file"))?;
        if !metadata.is_file() {
            return Err(ContentError::refused(
                "unsafe_path",
                String::from_utf8_lossy(path),
            ));
        }
        Ok(file)
    }

    /// The names in the directory `path` names; the root itself for an empty
    /// path. `None` when it does not exist.
    pub(super) fn entries(&self, path: &[u8]) -> Result<Option<Vec<OsString>>, ContentError> {
        let parts = if path.is_empty() {
            Vec::new()
        } else {
            components(path)?
        };
        let Some(directory) = self.directory(&parts, false, &mut Vec::new())? else {
            return Ok(None);
        };
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(&directory).map_err(errno("list a directory"))? {
            let entry = entry.map_err(errno("list a directory"))?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsString::from_vec(name.to_vec()));
            }
        }
        names.sort();
        Ok(Some(names))
    }

    /// Creates the new file `path` with `mode`, creating missing parents.
    ///
    /// # Errors
    ///
    /// `path_exists` when something already has the name.
    pub(super) fn create_file(
        &self,
        path: &[u8],
        mode: u32,
        created: &mut Vec<Vec<u8>>,
    ) -> Result<File, ContentError> {
        let (directory, name) = self
            .parent(path, true, created)?
            .ok_or_else(|| ContentError::refused("unsafe_path", "no parent directory"))?;
        fs::openat(
            &directory,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode_of(mode),
        )
        .map(File::from)
        .map_err(|error| match error {
            Errno::EXIST => {
                ContentError::refused("path_exists", String::from_utf8_lossy(path).into_owned())
            }
            other => errno("create a file")(other),
        })
    }

    /// Creates the link `path` pointing at `target`, creating missing parents.
    pub(super) fn create_link(
        &self,
        path: &[u8],
        target: &[u8],
        created: &mut Vec<Vec<u8>>,
    ) -> Result<(), ContentError> {
        let (directory, name) = self
            .parent(path, true, created)?
            .ok_or_else(|| ContentError::refused("unsafe_path", "no parent directory"))?;
        fs::symlinkat(OsStr::from_bytes(target), &directory, name).map_err(errno("create a link"))
    }

    /// Creates the directory `path`, which may exist already.
    pub(super) fn create_directory(
        &self,
        path: &[u8],
        created: &mut Vec<Vec<u8>>,
    ) -> Result<(), ContentError> {
        self.directory(&components(path)?, true, created).map(drop)
    }

    /// Removes the file or link `path`; a missing one is not an error.
    pub(super) fn remove_file(&self, path: &[u8]) -> Result<(), ContentError> {
        self.unlink(path, AtFlags::empty())
    }

    /// Removes the directory `path` when it is empty.
    pub(super) fn remove_empty_directory(&self, path: &[u8]) -> Result<(), ContentError> {
        self.unlink(path, AtFlags::REMOVEDIR)
    }

    fn unlink(&self, path: &[u8], flags: AtFlags) -> Result<(), ContentError> {
        let Some((directory, name)) = self.parent(path, false, &mut Vec::new())? else {
            return Ok(());
        };
        match fs::unlinkat(&directory, name, flags) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(Errno::NOTEMPTY | Errno::EXIST) if flags == AtFlags::REMOVEDIR => Ok(()),
            Err(error) => Err(errno("remove a file")(error)),
        }
    }
}
