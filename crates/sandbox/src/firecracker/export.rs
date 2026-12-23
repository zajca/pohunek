//! Storing what a guest exports: the bytes of its transfers, copied into the
//! spool of the instance without being read.
//!
//! An export is staged and then published by a rename: `final` for the one a
//! guest makes once its program ended, `live` for one the host asked for. Only
//! a `final` one says that nothing later can be on the disk. The importer
//! claims a published export by renaming it, so a new one never changes under
//! it.

// Rust guideline compliant 2026-12-23

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::import::{
    stream, COMMITS, EXPORT_DEADLINE, EXPORT_FINAL, EXPORT_LIVE, LIMITS, SNAPSHOT,
};

/// The spool, in the instance directory.
pub(super) const SPOOL: &str = "export";
/// The export being received.
const INCOMING: &str = "incoming";
/// A published export made once the program ended.
const FINAL: &str = "final";
/// A published export the host asked for while the program ran.
const LIVE: &str = "live";
/// The export the importer holds.
const CLAIMED: &str = "claimed";
/// Marks an export that nothing on the disk is newer than.
const COMPLETE: &str = "complete";
/// What a client that asked for an export reads once it is published.
pub(super) const PUBLISHED: u8 = 1;
/// Pause between two looks for a connection.
const POLL: Duration = Duration::from_millis(20);

/// The thread that stores the exports of one launch.
pub(super) struct Receiver {
    ended: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Receiver {
    /// Listens on `port`, which does not block, and stores into the spool of
    /// the instance in `directory`. Each client of `waiting` is told once the
    /// next export is published, and dropped when that export fails.
    pub(super) fn start(
        port: UnixListener,
        directory: &Path,
        waiting: mpsc::Receiver<UnixStream>,
    ) -> io::Result<Self> {
        let spool = directory.join(SPOOL);
        create_directory(&spool)?;
        // What an earlier launch left says nothing about the runs after it.
        if spool.join(FINAL).is_dir() {
            remove_directory(&spool.join(LIVE))?;
            remove(&spool.join(FINAL).join(COMPLETE))?;
            fs::rename(spool.join(FINAL), spool.join(LIVE))?;
        }
        let ended = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&ended);
        let thread = thread::Builder::new()
            .name("export".to_owned())
            .spawn(move || receive(&port, &spool, &waiting, &stop))?;
        Ok(Self { ended, thread })
    }

    /// Ends the thread. For when the machine is gone: a transfer it was still
    /// sending ends short and is dropped.
    pub(super) fn finish(self) {
        self.ended.store(true, Ordering::Release);
        // A panic of the thread leaves no export behind: it renames last.
        let _ = self.thread.join();
    }
}

fn receive(
    port: &UnixListener,
    spool: &Path,
    waiting: &mpsc::Receiver<UnixStream>,
    ended: &AtomicBool,
) {
    while !ended.load(Ordering::Acquire) {
        match port.accept() {
            Ok((guest, _)) => {
                let stored = store(guest, spool);
                for mut client in waiting.try_iter() {
                    if stored.is_ok() {
                        // A client that gave up reads the export later.
                        let _ = client.write_all(&[PUBLISHED]);
                    }
                }
                // An export that cannot be stored is absent, which the import
                // and whoever asked for it report.
                if let Err(error) = stored {
                    let _ = io::stderr().write_fmt(format_args!(
                        "the sandbox's export was not stored: {error}\r\n"
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(_closed) => return,
        }
    }
}

/// One connection of a guest: the kind, the commits and then the snapshot.
fn store(mut guest: UnixStream, spool: &Path) -> io::Result<()> {
    guest.set_nonblocking(false)?;
    guest.set_read_timeout(Some(EXPORT_DEADLINE))?;
    guest.set_write_timeout(Some(EXPORT_DEADLINE))?;
    let mut kind = [0];
    guest.read_exact(&mut kind)?;
    let target = match kind[0] {
        EXPORT_FINAL => FINAL,
        EXPORT_LIVE => LIVE,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "an export of no kind",
            ))
        }
    };
    let staged = spool.join(INCOMING);
    remove_directory(&staged)?;
    create_directory(&staged)?;
    receive_into(&mut guest, &staged.join(COMMITS))?;
    stream::confirm(&mut guest)?;
    // A snapshot that does not arrive never holds back the commits.
    let snapshot = receive_into(&mut guest, &staged.join(SNAPSHOT));
    if target == FINAL {
        File::create(staged.join(COMPLETE))?.sync_all()?;
    }
    publish(spool, target)?;
    if snapshot.is_ok() {
        stream::confirm(&mut guest)?;
    }
    Ok(())
}

fn receive_into(guest: &mut UnixStream, path: &Path) -> io::Result<()> {
    let part = path.with_extension("partial");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)?;
    if let Err(error) = stream::receive(guest, &mut file, LIMITS.transfer_bytes) {
        remove(&part)?;
        return Err(error);
    }
    file.sync_all()?;
    fs::rename(&part, path)
}

fn publish(spool: &Path, target: &str) -> io::Result<()> {
    remove_directory(&spool.join(target))?;
    fs::rename(spool.join(INCOMING), spool.join(target))?;
    if target == FINAL {
        remove_directory(&spool.join(LIVE))?;
    }
    File::open(spool)?.sync_all()
}

/// Takes the newest published export of `spool` for an import, or the one an
/// import was given before and did not finish. Returns where it is and whether
/// nothing on the disk is newer than it, `None` when there is none.
pub(super) fn claim(spool: &Path) -> io::Result<Option<(PathBuf, bool)>> {
    let claimed = spool.join(CLAIMED);
    if let Some(published) = [FINAL, LIVE]
        .iter()
        .map(|name| spool.join(name))
        .find(|directory| directory.is_dir())
    {
        remove_directory(&claimed)?;
        fs::rename(published, &claimed)?;
    }
    if !claimed.is_dir() {
        return Ok(None);
    }
    let complete = claimed.join(COMPLETE).is_file();
    Ok(Some((claimed, complete)))
}

fn create_directory(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

fn remove_directory(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
