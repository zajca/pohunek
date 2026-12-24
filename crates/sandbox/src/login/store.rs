//! Atomic 0600 storage for login files.

// Rust guideline compliant 2026-12-22

use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use rustix::fs::{open, Mode, OFlags};

use super::{LoginError, LoginFile};

/// Largest accepted login file, in bytes.
pub const MAX_LOGIN_FILE_BYTES: u64 = 64 * 1024;

/// Writes a login file atomically into `dir` with mode 0600.
///
/// The directory is created if missing and its mode is forced to 0700. A
/// private temporary file is written, fsynced and renamed over
/// `<dir>/<name>.json`.
///
/// # Errors
///
/// Returns an error when the entry is invalid, the directory cannot be
/// prepared or the temporary file cannot be written or renamed.
pub fn write(dir: &Path, file: &LoginFile) -> Result<(), LoginError> {
    file.validate()?;
    ensure_private_dir(dir)?;
    let target = dir.join(format!("{}.json", file.name));
    let encoded = serde_json::to_vec_pretty(file)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".login-")
        .tempfile_in(dir)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(&encoded)?;
    temp.as_file().sync_all()?;
    temp.persist(&target)
        .map_err(|error| LoginError::Io(error.error))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Reads and validates one login file from `dir`.
///
/// The file is opened with `O_NOFOLLOW`, checked as a regular file owned by
/// the current user with one link and mode 0600, bounded to 64 KiB, parsed
/// with unknown-key refusal and validated.
///
/// # Errors
///
/// Returns an error when the name is unsafe, the file cannot be opened or
/// read, any metadata check fails, the JSON is malformed or the entry is
/// invalid.
pub fn read(dir: &Path, name: &str) -> Result<LoginFile, LoginError> {
    if !super::valid_login_name(name) {
        return Err(LoginError::InvalidName);
    }
    let path = dir.join(format!("{name}.json"));
    let fd = match open(
        path.as_path(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(error) if error == rustix::io::Errno::LOOP => {
            return Err(LoginError::Symlink);
        }
        Err(error) => return Err(LoginError::Io(std::io::Error::from(error))),
    };
    let file = fs::File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(LoginError::NotRegular);
    }
    if metadata.uid() != rustix::process::getuid().as_raw() {
        return Err(LoginError::WrongOwner);
    }
    if metadata.nlink() != 1 {
        return Err(LoginError::HardLinks);
    }
    let mode = metadata.mode() & 0o777;
    if mode != 0o600 {
        return Err(LoginError::UnsafeMode(mode));
    }
    if metadata.len() > MAX_LOGIN_FILE_BYTES {
        return Err(LoginError::TooLarge);
    }
    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_LOGIN_FILE_BYTES + 1);
    limited.read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_LOGIN_FILE_BYTES {
        return Err(LoginError::TooLarge);
    }
    let parsed: LoginFile = serde_json::from_slice(&bytes)?;
    parsed.validate()?;
    Ok(parsed)
}

/// Lists all login files in `dir`, sorted by name.
///
/// A missing directory is an empty list.
///
/// # Errors
///
/// Returns an error when the directory cannot be read or any login file in it
/// is invalid.
pub fn list(dir: &Path) -> Result<Vec<LoginFile>, LoginError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(".json") else {
            continue;
        };
        if super::valid_login_name(stem) {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    let mut logins = Vec::with_capacity(names.len());
    for name in names {
        logins.push(read(dir, &name)?);
    }
    Ok(logins)
}

/// Removes one login file from `dir`.
///
/// # Errors
///
/// Returns an error when the name is unsafe or the file cannot be removed.
pub fn remove(dir: &Path, name: &str) -> Result<(), LoginError> {
    if !super::valid_login_name(name) {
        return Err(LoginError::InvalidName);
    }
    fs::remove_file(dir.join(format!("{name}.json")))?;
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), LoginError> {
    fs::create_dir_all(dir)?;
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir() {
        return Err(LoginError::NotADirectory);
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
