//! The egress jail, what the guest asks it for and how it gets its listener.

use std::io;
use std::os::fd::AsFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::Policy;
use crate::jail::{Access, Jail, Mount, Network, OpenedFile, Source};
use crate::SandboxError;

/// Longest request of the guest.
pub const MAX_REQUEST_BYTES: usize = 512;
/// The egress program inside its jail.
const PROGRAM: &str = "/pohunek-sandbox";
/// The host file that names the DNS servers. Names are asked for with a final
/// dot, which no hosts file entry matches, so none is given to the jail.
const RESOLVER_FILE: &str = "/etc/resolv.conf";

/// What the guest asks for, one per connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Whether a name has an address.
    Resolve {
        /// The name.
        name: String,
    },
    /// A TCP connection, carried over the same stream once accepted.
    Connect {
        /// A name or an address.
        host: String,
        /// Destination port.
        port: u16,
    },
}

/// The jail of an egress process: `supervisor` is this program, linked
/// statically, and `policy` is what it lets through.
///
/// It has the host's network, so it restricts its own sockets before it serves.
///
/// # Errors
///
/// Returns [`SandboxError`] when the program cannot be opened or the policy
/// cannot be written.
pub fn jail(supervisor: &Path, policy: &Policy) -> Result<Jail, SandboxError> {
    let failed = |source| crate::artifact::io_error(supervisor, source);
    let program = OpenedFile::open(supervisor).map_err(failed)?;
    let mut mounts = vec![Mount {
        source: Source::Opened(Arc::new(program)),
        inside: PROGRAM.into(),
        access: Access::ReadOnly,
    }];
    // Often a link into a directory that changes at run time.
    match std::fs::canonicalize(RESOLVER_FILE) {
        Ok(target) => mounts.push(Mount {
            source: Source::Path(target),
            inside: RESOLVER_FILE.into(),
            access: Access::ReadOnly,
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    let policy = serde_json::to_string(policy).map_err(|error| failed(error.into()))?;
    Ok(Jail {
        network: Network::Host,
        mounts,
        program: PROGRAM.into(),
        args: vec!["egress".into(), "--policy".into(), policy.into()],
        keep_open: None,
        env: Vec::new(),
    })
}

/// Sends the guest port's listener to an egress process over its standard
/// input.
///
/// # Errors
///
/// Returns the error of the socket.
pub fn hand_over(egress: &UnixStream, listener: &UnixListener) -> io::Result<()> {
    crate::handoff::send(egress, &[listener.as_fd()])
}
