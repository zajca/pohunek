//! The owner inside the guest: the same name, number and home path, because
//! programs contain absolute paths. The boundary is the machine, so the user
//! may become root.

// Rust guideline compliant 2026-12-23

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{lchown, DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;

use pohunek_sandbox::control::GuestUser;

/// Where the account files are.
const ETC: &str = "/etc";
/// The shell of the account.
const SHELL: &str = "/bin/bash";
/// Mode of a home directory.
const HOME_MODE: u32 = 0o750;
/// Mode of a directory made on the way to one of the user's.
const DIRECTORY_MODE: u32 = 0o755;
/// Mode `sudo` requires of a file of rules.
const SUDOERS_MODE: u32 = 0o440;

/// The name every guest has, so that nothing of the host is named in it.
const HOST_NAME: &str = "sandbox";

/// Gives the machine its host name, which `sudo` also resolves from the hosts
/// file rather than by asking the network.
pub(crate) fn name_machine() -> io::Result<()> {
    rustix::system::sethostname(HOST_NAME.as_bytes())?;
    let hosts = Path::new(ETC).join("hosts");
    let mut text = match fs::read_to_string(&hosts) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        text => text?,
    };
    let line = format!("127.0.1.1 {HOST_NAME}");
    // The root keeps what an earlier run wrote.
    if text.lines().any(|known| known == line) {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&line);
    text.push('\n');
    fs::write(hosts, text)
}

/// Writes the account of `user` in place of any the image has with its name or
/// number, lets it run `sudo` without a password and makes its home.
pub(crate) fn set_up(user: &GuestUser) -> io::Result<()> {
    let etc = Path::new(ETC);
    let GuestUser {
        name,
        uid,
        gid,
        home,
    } = user;
    replace(
        &etc.join("passwd"),
        name,
        *uid,
        &format!("{name}:x:{uid}:{gid}::{home}:{SHELL}"),
    )?;
    replace(&etc.join("group"), name, *gid, &format!("{name}:x:{gid}:"))?;
    // `sudo` asks the account for its validity, which this file holds.
    replace(
        &etc.join("shadow"),
        name,
        *uid,
        &format!("{name}:*:19000:0:99999:7:::"),
    )?;
    let rules = etc.join("sudoers.d/pohunek");
    fs::write(&rules, format!("{name} ALL=(ALL:ALL) NOPASSWD:ALL\n"))?;
    fs::set_permissions(&rules, fs::Permissions::from_mode(SUDOERS_MODE))?;
    let home = Path::new(home);
    create_for(user, home)?;
    fs::set_permissions(home, fs::Permissions::from_mode(HOME_MODE))?;
    lchown(home, Some(*uid), Some(*gid))
}

/// Puts `line` into the file of accounts at `path`, dropping every entry with
/// its name or with the number in the third field.
fn replace(path: &Path, name: &str, number: u32, line: &str) -> io::Result<()> {
    let old = match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        old => old?,
    };
    let number = number.to_string();
    let mut new: String = old
        .lines()
        .filter(|entry| {
            let mut fields = entry.split(':');
            let same_name = fields.next() == Some(name);
            // The third field is a number in `passwd` and `group` only.
            let same_number = fields.nth(1) == Some(number.as_str()) && !path.ends_with("shadow");
            !same_name && !same_number
        })
        .fold(String::new(), |text, entry| text + entry + "\n");
    new.push_str(line);
    new.push('\n');
    fs::write(path, new)
}

/// Creates `directory` with what is missing above it; what is made at or below
/// the user's home is the user's.
pub(crate) fn create_for(user: &GuestUser, directory: &Path) -> io::Result<()> {
    if directory.symlink_metadata().is_ok() {
        return Ok(());
    }
    if let Some(parent) = directory.parent() {
        create_for(user, parent)?;
    }
    DirBuilder::new().mode(DIRECTORY_MODE).create(directory)?;
    if directory.starts_with(&user.home) {
        lchown(directory, Some(user.uid), Some(user.gid))?;
    }
    Ok(())
}

/// Gives `path` and everything in it to the user, following no link.
pub(crate) fn give(user: &GuestUser, path: &Path) -> io::Result<()> {
    lchown(path, Some(user.uid), Some(user.gid))?;
    if path.symlink_metadata()?.is_dir() {
        for entry in fs::read_dir(path)? {
            give(user, &entry?.path())?;
        }
    }
    Ok(())
}
