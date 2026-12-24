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

/// Longest message of the host: a program's arguments and environment.
pub const MAX_HOST_MESSAGE_BYTES: usize = 256 * 1024;
/// Longest message of the guest, which the host reads from untrusted code.
pub const MAX_GUEST_MESSAGE_BYTES: usize = 4 * 1024;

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
