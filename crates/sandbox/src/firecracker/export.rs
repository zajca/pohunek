//! Storing what a guest exports: the bytes of its transfers, copied into the
//! spool of the instance without being read.

// Rust guideline compliant 2026-12-23

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::import::{stream, COMMITS, EXPORT_DEADLINE, LIMITS, SNAPSHOT};

/// The spool, in the instance directory.
pub(super) const SPOOL: &str = "export";
/// Pause between two looks for a connection.
const POLL: Duration = Duration::from_millis(20);

/// The thread that stores the transfers of one launch: the commits, then the
/// snapshot, in the order the guest connects.
pub(super) struct Receiver {
    ended: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Receiver {
    /// Listens on `port`, which does not block, and stores into the spool of
    /// the instance in `directory`.
    pub(super) fn start(port: UnixListener, directory: &Path) -> io::Result<Self> {
        let spool = directory.join(SPOOL);
        match fs::DirBuilder::new().mode(0o700).create(&spool) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let ended = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&ended);
        let thread = thread::Builder::new()
            .name("export".to_owned())
            .spawn(move || receive(&port, &spool, &stop))?;
        Ok(Self { ended, thread })
    }

    /// Ends the thread. For when the machine is gone: a transfer it was still
    /// sending ends short and is dropped.
    pub(super) fn finish(self) {
        self.ended.store(true, Ordering::Release);
        // A panic of the thread leaves no transfer behind: it renames last.
        let _ = self.thread.join();
    }
}

fn receive(port: &UnixListener, spool: &Path, ended: &AtomicBool) {
    let mut names = [COMMITS, SNAPSHOT].into_iter();
    while !ended.load(Ordering::Acquire) {
        match port.accept() {
            Ok((guest, _)) => {
                let Some(name) = names.next() else {
                    // A guest has two transfers to make.
                    continue;
                };
                // A transfer that cannot be stored is absent, which the
                // import reports.
                if let Err(error) = store(guest, spool, name) {
                    let _ = io::Write::write_fmt(
                        &mut io::stderr(),
                        format_args!("the sandbox's {name} were not stored: {error}\r\n"),
                    );
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(_closed) => return,
        }
    }
}

fn store(mut guest: UnixStream, spool: &Path, name: &str) -> io::Result<()> {
    guest.set_nonblocking(false)?;
    guest.set_read_timeout(Some(EXPORT_DEADLINE))?;
    guest.set_write_timeout(Some(EXPORT_DEADLINE))?;
    // The snapshot of an earlier export stands on other commits.
    if name == COMMITS {
        remove(&spool.join(SNAPSHOT))?;
    }
    let part: PathBuf = spool.join(format!("{name}.partial"));
    remove(&part)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)?;
    if let Err(error) = stream::receive(&mut guest, &mut file, LIMITS.transfer_bytes) {
        remove(&part)?;
        return Err(error);
    }
    file.sync_all()?;
    fs::rename(&part, spool.join(name))?;
    File::open(spool)?.sync_all()?;
    stream::confirm(&mut guest)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
