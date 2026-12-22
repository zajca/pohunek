//! Binds and removes the two Unix sockets of one worker.
//!
//! The control socket serves the daemon. The hook socket, in a directory of
//! its own below it, accepts hook reports and nothing else, so it can be handed
//! to a program that must not reach the control socket. One advisory lock in
//! the control directory covers both.

// Rust guideline compliant 2026-12-22

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use pohunek_platform::filesystem::{
    AdvisoryLock, EntryIdentity, EntryKind, FsError, MoveOutcome, StageOutcome, TrustedDir,
};
use pohunek_platform::paths::{self, validate_socket_path, Platform, SocketKind};
use tokio::net::{UnixListener, UnixStream};

use crate::WorkerError;

/// Owner-only mode of the socket directories.
const SOCKET_DIRECTORY_MODE: u32 = 0o700;
/// Owner-only mode of the sockets and the lock file.
const SOCKET_MODE: u32 = 0o600;
/// Lock that one worker holds while its sockets are published.
pub(super) const SOCKET_LOCK_NAME: &str = ".worker.lock";
/// Name prefix a socket is moved to before it is removed.
const STALE_PREFIX: &str = ".pohunek-worker-stale-";

/// Both listeners of one worker and the authority to remove their sockets.
#[derive(Debug)]
pub(super) struct Endpoints {
    pub(super) control: UnixListener,
    pub(super) hook: UnixListener,
    /// Published path of the hook socket.
    pub(super) hook_path: PathBuf,
    pub(super) lease: EndpointLease,
}

/// Removes both sockets when dropped.
///
/// The field order is the drop order: the sockets go before the lock that
/// keeps another worker from publishing under the same names.
#[derive(Debug)]
pub(super) struct EndpointLease {
    _hook: SocketLease,
    _control: SocketLease,
    _authority: AdvisoryLock,
}

#[derive(Debug)]
struct SocketLease {
    directory: TrustedDir,
    name: OsString,
    identity: EntryIdentity,
}

impl Drop for SocketLease {
    fn drop(&mut self) {
        if let Ok(StageOutcome::Staged(entry)) =
            self.directory
                .stage_random(&self.name, STALE_PREFIX, self.identity)
        {
            let _ = entry.remove();
        }
    }
}

/// Publishes the control socket at `control_path` and the hook socket below it.
///
/// A failure removes whatever this call published.
///
/// # Errors
///
/// Returns [`WorkerError`] for a path over the platform limit, an unsafe
/// directory, a socket that already accepts connections, or a bind failure.
pub(super) async fn bind(
    control_path: &Path,
    platform: Platform,
) -> Result<Endpoints, WorkerError> {
    let hook_path = paths::worker_hook_socket(control_path);
    for path in [control_path, hook_path.as_path()] {
        validate_socket_path(path, platform, SocketKind::Worker)?;
    }
    let (directory, name) = open_parent(control_path)?;
    let authority = directory.acquire_lock(SOCKET_LOCK_NAME, SOCKET_MODE)?;
    let (hook_directory, hook_name) = open_parent(&hook_path)?;
    // Both sockets are bound under staged names in the control directory, so the
    // hook socket never needs a longer bind path than the control socket.
    let (hook, hook_lease) =
        publish(&directory, hook_directory, hook_name, &hook_path, platform).await?;
    let staging = open_parent(control_path)?.0;
    let (control, control_lease) =
        publish(&staging, directory, name, control_path, platform).await?;
    Ok(Endpoints {
        control,
        hook,
        hook_path,
        lease: EndpointLease {
            _hook: hook_lease,
            _control: control_lease,
            _authority: authority,
        },
    })
}

fn open_parent(path: &Path) -> Result<(TrustedDir, OsString), WorkerError> {
    let invalid = |reason: &'static str| WorkerError::Filesystem {
        path: path.to_path_buf(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, reason),
    };
    let parent = path
        .parent()
        .ok_or_else(|| invalid("socket has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("socket has no filename"))?
        .to_os_string();
    let directory = TrustedDir::open_or_create_absolute(parent, SOCKET_DIRECTORY_MODE)?;
    Ok((directory, name))
}

/// Binds a staged socket in `staging` and renames it to `name` in `directory`.
async fn publish(
    staging: &TrustedDir,
    directory: TrustedDir,
    name: OsString,
    path: &Path,
    platform: Platform,
) -> Result<(UnixListener, SocketLease), WorkerError> {
    remove_stale(&directory, &name, path).await?;
    let longest_bind_path = paths::longest_staged_socket_path(staging.path());
    validate_socket_path(&longest_bind_path, platform, SocketKind::Worker)?;
    let (bind_name, std_listener, identity) =
        staging.bind_unix_listener_staged(paths::STAGED_SOCKET_PREFIX, SOCKET_MODE)?;
    let mut pending = PendingSocket::new(staging, bind_name.clone(), identity);
    let bind_path = staging.path().join(&bind_name);
    std_listener
        .set_nonblocking(true)
        .map_err(|source| WorkerError::Socket {
            path: bind_path.clone(),
            source,
        })?;
    let listener = UnixListener::from_std(std_listener).map_err(|source| WorkerError::Socket {
        path: bind_path,
        source,
    })?;
    match staging.move_no_replace(&bind_name, &directory, &name) {
        Ok(MoveOutcome::Moved) => pending.published_as(&directory, &name),
        Err(error @ FsError::CommittedDurabilityUncertain { .. }) => {
            pending.published_as(&directory, &name);
            return Err(error.into());
        }
        Err(error) => return Err(error.into()),
        Ok(MoveOutcome::DestinationExists) => {
            return Err(WorkerError::Socket {
                path: path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "worker socket destination became occupied while binding",
                ),
            });
        }
        Ok(_) => {
            return Err(WorkerError::Filesystem {
                path: path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unsupported worker socket activation outcome",
                ),
            });
        }
    }
    if directory.entry_identity_with_mode(&name, EntryKind::Socket, SOCKET_MODE)? != Some(identity)
    {
        return Err(WorkerError::Filesystem {
            path: path.to_path_buf(),
            source: std::io::Error::other("activated worker socket identity changed"),
        });
    }
    pending.disarm();
    drop(pending);
    Ok((
        listener,
        SocketLease {
            directory,
            name,
            identity,
        },
    ))
}

/// Removes a socket at `name` that nothing listens on.
async fn remove_stale(
    directory: &TrustedDir,
    name: &OsStr,
    path: &Path,
) -> Result<(), WorkerError> {
    let Some(identity) =
        directory.entry_identity_with_mode(name, EntryKind::Socket, SOCKET_MODE)?
    else {
        return Ok(());
    };
    match UnixStream::connect(path).await {
        Ok(_) => Err(WorkerError::Socket {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "worker socket already accepts connections",
            ),
        }),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            match directory.stage_random(name, STALE_PREFIX, identity)? {
                StageOutcome::Staged(entry) => {
                    let _ = entry.remove()?;
                    Ok(())
                }
                StageOutcome::Missing | StageOutcome::IdentityChanged => Ok(()),
                StageOutcome::DestinationExists => Err(WorkerError::Filesystem {
                    path: path.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "worker socket cleanup staging name already exists",
                    ),
                }),
                _ => Err(WorkerError::Filesystem {
                    path: path.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "unsupported worker socket staging outcome",
                    ),
                }),
            }
        }
        Err(source) => Err(WorkerError::Socket {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Removes a bound socket unless its publication completed.
struct PendingSocket<'a> {
    directory: &'a TrustedDir,
    name: OsString,
    identity: EntryIdentity,
    armed: bool,
}

impl<'a> PendingSocket<'a> {
    fn new(directory: &'a TrustedDir, name: OsString, identity: EntryIdentity) -> Self {
        Self {
            directory,
            name,
            identity,
            armed: true,
        }
    }

    fn published_as(&mut self, directory: &'a TrustedDir, name: &OsStr) {
        self.directory = directory;
        self.name = name.to_os_string();
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingSocket<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(StageOutcome::Staged(entry)) =
                self.directory
                    .stage_random(&self.name, STALE_PREFIX, self.identity)
            {
                let _ = entry.remove();
            }
        }
    }
}

/// Sets the send and receive buffer sizes of one accepted socket.
pub(super) fn set_socket_buffers(stream: &UnixStream, bytes: usize) -> Result<(), WorkerError> {
    nix::sys::socket::setsockopt(stream, nix::sys::socket::sockopt::SndBuf, &bytes)
        .and_then(|()| {
            nix::sys::socket::setsockopt(stream, nix::sys::socket::sockopt::RcvBuf, &bytes)
        })
        .map_err(|errno| WorkerError::Protocol(format!("socket buffer size was refused: {errno}")))
}

#[cfg(test)]
mod pending_socket_tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn pending_worker_socket_guard_follows_the_published_name() {
        let temporary =
            pohunek_test_support::tempdir().expect("create worker socket guard fixture");
        std::fs::set_permissions(
            temporary.path(),
            std::fs::Permissions::from_mode(SOCKET_DIRECTORY_MODE),
        )
        .expect("set private fixture mode");
        let directory = TrustedDir::open_absolute(temporary.path(), SOCKET_DIRECTORY_MODE)
            .expect("open worker socket guard fixture");
        let (staged_name, listener, identity) = directory
            .bind_unix_listener_staged(".s", SOCKET_MODE)
            .expect("bind staged worker socket");
        let mut pending = PendingSocket::new(&directory, staged_name.clone(), identity);
        assert_eq!(
            directory
                .move_no_replace(&staged_name, &directory, "worker.sock")
                .expect("publish worker socket"),
            MoveOutcome::Moved
        );
        pending.published_as(&directory, std::ffi::OsStr::new("worker.sock"));
        drop(listener);
        drop(pending);

        assert!(!temporary.path().join("worker.sock").exists());
    }
}
