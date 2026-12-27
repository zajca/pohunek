//! Messages on the control port after the launch gate.
//!
//! A message is its length as four little-endian bytes and then JSON. Each
//! direction has a bound, checked before the body is read, so a peer cannot
//! make the reader hold more than that.

use std::io::{self, Read, Write};

use std::fmt;
use std::path::{Component, Path};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::checkout::{Checkout, MAX_CHECKOUT_MESSAGE_BYTES};
use crate::probe::{ToolProbeDisk, ToolProbeFailure};
use crate::tools::ToolFolders;
use crate::PlanError;

/// Longest message of the host: a program's arguments, environment and guest
/// files.
pub const MAX_HOST_MESSAGE_BYTES: usize = 512 * 1024;
/// Most total raw bytes carried by `HostMessage::Start::files`.
pub const MAX_GUEST_FILES_BYTES: usize = 192 * 1024;
/// Most files carried by `HostMessage::Start::files`.
pub const MAX_GUEST_FILES: usize = 32;
/// Longest message of the guest, which the host reads from untrusted code.
pub const MAX_GUEST_MESSAGE_BYTES: usize = 4 * 1024;

/// A file written inside the guest before the program starts.
///
/// The bytes are base64-encoded on the wire so the full [`MAX_GUEST_FILES_BYTES`]
/// fits inside [`MAX_HOST_MESSAGE_BYTES`] alongside the program and checkout.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestFile {
    /// Direct absolute destination path inside the guest.
    pub path: String,
    /// Raw file bytes.
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
    /// Owner-only file mode (`0o400`, `0o500`, or `0o600`).
    pub mode: u32,
}

impl fmt::Debug for GuestFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuestFile")
            .field("path", &self.path)
            .field("bytes", &self.bytes.len())
            .field("mode", &format_args!("{:#o}", self.mode))
            .finish()
    }
}

mod base64_bytes {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        STANDARD.decode(encoded).map_err(D::Error::custom)
    }
}

/// Validates guest files before they are persisted, sent, or written.
///
/// # Errors
///
/// Returns [`PlanError::GuestFiles`] for too many files, more than
/// [`MAX_GUEST_FILES_BYTES`] total bytes, duplicate paths, unsafe modes, or
/// non-direct absolute paths.
pub fn validate_guest_files(files: &[GuestFile]) -> Result<(), PlanError> {
    if files.len() > MAX_GUEST_FILES {
        return Err(PlanError::GuestFiles(format!(
            "at most {MAX_GUEST_FILES} files are allowed"
        )));
    }
    let mut total: usize = 0;
    let mut seen = std::collections::BTreeSet::new();
    for file in files {
        let path = Path::new(&file.path);
        let direct = !file.path.is_empty()
            && !file.path.contains('\0')
            && path.is_absolute()
            && path.parent().is_some()
            && path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        if !direct {
            return Err(PlanError::GuestFiles(format!(
                "path `{}` is not a direct absolute path",
                file.path
            )));
        }
        if !seen.insert(file.path.as_str()) {
            return Err(PlanError::GuestFiles(format!(
                "path `{}` is listed twice",
                file.path
            )));
        }
        if !matches!(file.mode, 0o400 | 0o500 | 0o600) {
            return Err(PlanError::GuestFiles(format!(
                "mode {:#o} for `{}` is not an owner-only mode",
                file.mode, file.path
            )));
        }
        total = total.saturating_add(file.bytes.len());
        if total > MAX_GUEST_FILES_BYTES {
            return Err(PlanError::GuestFiles(format!(
                "total guest files exceed {MAX_GUEST_FILES_BYTES} bytes"
            )));
        }
    }
    Ok(())
}

/// Writes `files` beneath `root` without following symlinks at any directory
/// component or target path.
///
/// # Errors
///
/// Returns an `io::Error` if validation fails, any path component is a symlink,
/// or writing/ownership/permissions fail.
pub fn write_guest_files_under(
    root: &Path,
    files: &[GuestFile],
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    use rustix::fs::{fchmod, fchown, mkdirat, openat, Gid, Mode, OFlags, Uid};

    validate_guest_files(files)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_mode = Mode::from_raw_mode(0o700);
    for file in files {
        let rel = Path::new(&file.path)
            .strip_prefix("/")
            .map_err(|_err| io::Error::new(io::ErrorKind::InvalidInput, "path must be absolute"))?;
        let Some(file_name) = rel.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing file name",
            ));
        };
        let mut dir_fd = openat(rustix::fs::CWD, root, dir_flags, Mode::empty())
            .map_err(|errno| io::Error::from_raw_os_error(errno.raw_os_error()))?;
        if let Some(parent) = rel.parent() {
            for component in parent.components() {
                let Component::Normal(name) = component else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "non-normal component",
                    ));
                };
                match mkdirat(&dir_fd, name, dir_mode) {
                    Ok(()) => {
                        if let Some((uid, gid)) = owner {
                            let child = openat(&dir_fd, name, dir_flags, Mode::empty()).map_err(
                                |errno| io::Error::from_raw_os_error(errno.raw_os_error()),
                            )?;
                            let _ =
                                fchown(&child, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)));
                            dir_fd = child;
                            continue;
                        }
                    }
                    Err(errno) if errno == rustix::io::Errno::EXIST => {}
                    Err(errno) => return Err(io::Error::from_raw_os_error(errno.raw_os_error())),
                }
                dir_fd = openat(&dir_fd, name, dir_flags, Mode::empty())
                    .map_err(|errno| io::Error::from_raw_os_error(errno.raw_os_error()))?;
            }
        }
        let file_flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file_mode = match file.mode {
            0o400 => Mode::RUSR,
            0o500 => Mode::RUSR | Mode::XUSR,
            0o600 => Mode::RUSR | Mode::WUSR,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsupported guest file mode {other:#o}"),
                ));
            }
        };
        let fd = openat(&dir_fd, file_name, file_flags, file_mode)
            .map_err(|errno| io::Error::from_raw_os_error(errno.raw_os_error()))?;
        let mut out = std::fs::File::from(fd);
        out.write_all(&file.bytes)?;
        fchmod(&out, file_mode)
            .map_err(|errno| io::Error::from_raw_os_error(errno.raw_os_error()))?;
        if let Some((uid, gid)) = owner {
            fchown(&out, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
                .map_err(|errno| io::Error::from_raw_os_error(errno.raw_os_error()))?;
        }
    }
    Ok(())
}

/// The program a sandbox runs, with its paths in the guest.
///
/// It belongs to one launch, is never written to the host's disk and may carry
/// credentials in its environment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    /// The program and its arguments.
    pub argv: Vec<String>,
    /// Its whole environment.
    pub env: Vec<(String, String)>,
    /// Its working directory.
    pub cwd: String,
}

impl Program {
    /// Requires something to run in an absolute directory.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::NoProgram`], [`PlanError::Path`] or
    /// [`PlanError::ProgramSize`].
    pub fn validate(&self) -> Result<(), PlanError> {
        if self.argv.is_empty() {
            return Err(PlanError::NoProgram);
        }
        let cwd = Path::new(&self.cwd);
        let direct = cwd.is_absolute()
            && cwd
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        if !direct {
            return Err(PlanError::Path(cwd.to_path_buf()));
        }
        if self.fits_the_start_message() {
            Ok(())
        } else {
            Err(PlanError::ProgramSize(MAX_HOST_MESSAGE_BYTES))
        }
    }

    /// Whether the message that starts this program stays within what the
    /// guest reads, with the longest form of its other fields.
    fn fits_the_start_message(&self) -> bool {
        let start = HostMessage::Start {
            program: self.clone(),
            size: Size {
                rows: u16::MAX,
                cols: u16::MAX,
            },
            network: false,
            login: false,
            checkout: None,
            user: Some(GuestUser {
                name: "a".repeat(MAX_USER_NAME_BYTES),
                uid: u32::MAX,
                gid: u32::MAX,
                home: "a".repeat(MAX_HOME_BYTES),
            }),
            tools: Vec::new(),
            files: Vec::new(),
        };
        serde_json::to_vec(&start).is_ok_and(|message| {
            message.len() <= MAX_HOST_MESSAGE_BYTES - MAX_CHECKOUT_MESSAGE_BYTES
        })
    }
}

/// Arguments and environment can carry credentials, so only their number and
/// the directory are shown.
impl fmt::Debug for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Program")
            .field("arguments", &self.argv.len())
            .field("environment", &self.env.len())
            .field("cwd", &self.cwd)
            .finish()
    }
}

/// The size of a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Size {
    /// Rows.
    pub rows: u16,
    /// Columns.
    pub cols: u16,
}

/// Longest account name a guest takes.
const MAX_USER_NAME_BYTES: usize = 32;
/// The account name of an owner whose own cannot be one in the guest.
const PLAIN_USER_NAME: &str = "owner";
/// Longest home path a guest takes.
const MAX_HOME_BYTES: usize = 1024;

/// Who the program is inside the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestUser {
    /// The account name.
    pub name: String,
    /// Its number.
    pub uid: u32,
    /// The number of its group.
    pub gid: u32,
    /// Its home directory.
    pub home: String,
}

impl GuestUser {
    /// The guest's account of an owner. A name the account files cannot carry
    /// becomes a plain one. `None` for root and for a home that is no plain
    /// absolute path: the program then runs as the guest's root.
    #[must_use]
    pub fn of(name: &str, uid: u32, gid: u32, home: &str) -> Option<Self> {
        let path = Path::new(home);
        let plain_home = path.is_absolute()
            && home.len() <= MAX_HOME_BYTES
            && home != "/"
            && !home.contains([':', '\n'])
            && path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        if uid == 0 || !plain_home {
            return None;
        }
        let plain_name = name.len() <= MAX_USER_NAME_BYTES
            && name != "root"
            && name.starts_with(|first: char| first.is_ascii_lowercase() || first == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        Some(Self {
            name: if plain_name { name } else { PLAIN_USER_NAME }.to_owned(),
            uid,
            gid,
            home: home.to_owned(),
        })
    }
}

/// What the host tells the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[expect(
    clippy::large_enum_variant,
    reason = "one start message exists per session, and its size is of no account"
)]
pub enum HostMessage {
    /// Run the program on a terminal of this size.
    Start {
        /// What to run.
        program: Program,
        /// The terminal's size.
        size: Size,
        /// Whether the guest sets up its network.
        network: bool,
        /// Whether the guest forwards a login listener to the login port.
        #[serde(default)]
        login: bool,
        /// The repository it works in, from the seed disk.
        checkout: Option<Checkout>,
        /// Who it runs as; absent for the guest's root.
        user: Option<GuestUser>,
        /// What it mounts from each tool disk, in their order.
        tools: Vec<ToolFolders>,
        /// Private hook and recipe files written before the program starts.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<GuestFile>,
    },
    /// The terminal changed size.
    Resize {
        /// The new size.
        size: Size,
    },
    /// Send what there is to take out now, while the program runs on.
    Export {
        /// The number of this request, higher than every earlier one. The
        /// export says which requests it is new enough for.
        request: u32,
    },
    /// End the program: ask it to terminate, and kill it after `grace_ms`.
    Stop {
        /// Milliseconds it has to exit.
        grace_ms: u64,
    },
    /// Ask the guest which programs of the tool disks do not start.
    ///
    /// The machine has no network, no seed and no login: it only reads the
    /// disks and starts the programs of their folders.
    ProbeTools {
        /// The tool disks to probe, in the order the machine carries them.
        disks: Vec<ToolProbeDisk>,
    },
}

/// What the guest tells the host. The host treats it as a claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum GuestMessage {
    /// The program ended with this status; a signal is reported as 128 plus
    /// its number. The disk is synced.
    Exited {
        /// Exit status.
        status: u8,
        /// Bytes of terminal output the guest sent, which the host waits for
        /// before it lets the machine end.
        output_bytes: u64,
    },
    /// The guest could not run the program.
    Failed {
        /// Why.
        reason: String,
    },
    /// The guest probed the tool disks and found the programs that do not
    /// start.
    ToolsProbed {
        /// The programs that did not start.
        failed: Vec<ToolProbeFailure>,
    },
}

/// How much of the login port a session used so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginUsage {
    /// Requests the host service carried.
    pub requests: u64,
    /// Requests the host service refused.
    pub refused: u64,
}

/// Writes `message`, refusing one longer than `limit`.
///
/// # Errors
///
/// Returns the error of the stream, or `InvalidInput` for a too long message.
pub fn send(to: &mut impl Write, message: &impl Serialize, limit: usize) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    let length = u32::try_from(body.len())
        .ok()
        .filter(|_| body.len() <= limit)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "message too long"))?;
    let mut frame = length.to_le_bytes().to_vec();
    frame.extend_from_slice(&body);
    to.write_all(&frame)
}

/// Reads one message of at most `limit` bytes.
///
/// # Errors
///
/// Returns the error of the stream, or `InvalidData` for a longer or malformed
/// message.
pub fn receive<T: DeserializeOwned>(from: &mut impl Read, limit: usize) -> io::Result<T> {
    let invalid = |reason: String| io::Error::new(io::ErrorKind::InvalidData, reason);
    let mut length = [0; 4];
    from.read_exact(&mut length)?;
    let length = usize::try_from(u32::from_le_bytes(length))
        .ok()
        .filter(|length| *length <= limit)
        .ok_or_else(|| invalid(format!("a message longer than {limit} bytes")))?;
    let mut body = vec![0; length];
    from.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|error| invalid(error.to_string()))
}
