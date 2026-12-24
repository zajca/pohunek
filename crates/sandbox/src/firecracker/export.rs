//! Storing what a guest exports: the bytes of its transfers, copied into the
//! spool of the instance without being read.
//!
//! An export is staged and then published by a rename: `final` for the one a
//! guest makes once its program ended, `live` for one the host asked for. Only
//! a `final` one says that nothing later can be on the disk. The importer
//! claims a published export by renaming it, so a new one never changes under
//! it, and whatever gives way to a newer one is renamed aside before it is
//! deleted.
//!
//! An export above the size limit is published as a note that says so, and
//! waits behind any export that is not taken in yet.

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
    stream, Header, COMMITS, EXPORT_DEADLINE, EXPORT_FINAL, EXPORT_LIVE, LIMITS, SNAPSHOT,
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
/// The note of an export that was too large to store.
const OVERSIZED: &str = "oversized";
/// Where a published export goes that gives way to a newer one.
const RETIRED: &str = "retired";
/// Where the claimed export waits while a newer one takes its place.
const REPLACED: &str = "replaced";
/// How often a claim looks again after a published export moved under it.
const CLAIM_TRIES: u32 = 8;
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
    /// the instance in `directory`. Each client of `waiting`, with the number
    /// of its request, is told once an export made after that request is
    /// published, and dropped when that export fails.
    pub(super) fn start(
        port: UnixListener,
        directory: &Path,
        waiting: mpsc::Receiver<(u32, UnixStream)>,
    ) -> io::Result<Self> {
        let spool = directory.join(SPOOL);
        create_directory(&spool)?;
        // What an earlier launch left says nothing about the runs after it,
        // also not what an import was given and did not finish.
        remove(&spool.join(CLAIMED).join(COMPLETE))?;
        for left in [RETIRED, REPLACED] {
            remove_directory(&spool.join(left))?;
        }
        if spool.join(FINAL).is_dir() {
            retire(&spool, LIVE)?;
            remove(&spool.join(FINAL).join(COMPLETE))?;
            // An import may have claimed it since.
            absent_is_done(fs::rename(spool.join(FINAL), spool.join(LIVE)))?;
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
    waiting: &mpsc::Receiver<(u32, UnixStream)>,
    ended: &AtomicBool,
) {
    let mut clients = Vec::new();
    while !ended.load(Ordering::Acquire) {
        match port.accept() {
            Ok((mut guest, _)) => {
                let (request, stored) = match opening(&mut guest) {
                    Ok((target, request)) => (request, store(guest, spool, target)),
                    Err(error) => (u32::MAX, Err(error)),
                };
                clients.extend(waiting.try_iter());
                clients.retain_mut(|(asked, client): &mut (u32, UnixStream)| {
                    let covered = *asked <= request;
                    if covered && stored.is_ok() {
                        // A client that gave up reads the export later.
                        let _ = client.write_all(&[PUBLISHED]);
                    }
                    !covered
                });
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

/// The kind of an export and the requests it covers: all up to the number
/// returned, which for a final one is every one.
fn opening(guest: &mut UnixStream) -> io::Result<(&'static str, u32)> {
    guest.set_nonblocking(false)?;
    guest.set_read_timeout(Some(EXPORT_DEADLINE))?;
    guest.set_write_timeout(Some(EXPORT_DEADLINE))?;
    let mut opening = [0; 5];
    guest.read_exact(&mut opening)?;
    let [kind, number @ ..] = opening;
    match kind {
        EXPORT_FINAL => Ok((FINAL, u32::MAX)),
        EXPORT_LIVE => Ok((LIVE, u32::from_le_bytes(number))),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "an export of no kind",
        )),
    }
}

/// The commits and then the snapshot of one export.
fn store(mut guest: UnixStream, spool: &Path, target: &str) -> io::Result<()> {
    let staged = spool.join(INCOMING);
    remove_directory(&staged)?;
    create_directory(&staged)?;
    if let Err(error) = receive_into(&mut guest, &staged.join(COMMITS)) {
        if stream::is_too_large(&error) {
            note(&staged.join(COMMITS))?;
            publish(spool, OVERSIZED)?;
        }
        return Err(error);
    }
    stream::confirm(&mut guest)?;
    // A snapshot that does not arrive never holds back the commits.
    let snapshot = receive_into(&mut guest, &staged.join(SNAPSHOT));
    if snapshot.as_ref().is_err_and(stream::is_too_large) {
        note(&staged.join(SNAPSHOT))?;
    }
    if target == FINAL {
        File::create(staged.join(COMPLETE))?.sync_all()?;
    }
    publish(spool, target)?;
    match snapshot {
        Ok(()) => stream::confirm(&mut guest),
        // The commits are published, so who asked for them is told.
        Err(error) => {
            let _ = io::stderr().write_fmt(format_args!(
                "the sandbox's snapshot was not stored: {error}\r\n"
            ));
            Ok(())
        }
    }
}

/// Writes a transfer that only says it was too large.
fn note(path: &Path) -> io::Result<()> {
    let header = Header {
        failure: Some(format!(
            "it is larger than {} MiB",
            LIMITS.transfer_bytes / (1024 * 1024)
        )),
        ..Header::default()
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    header.write(&mut file)?;
    file.sync_all()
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
    retire(spool, target)?;
    fs::rename(spool.join(INCOMING), spool.join(target))?;
    if target == FINAL {
        retire(spool, LIVE)?;
    }
    if target != OVERSIZED {
        retire(spool, OVERSIZED)?;
    }
    File::open(spool)?.sync_all()
}

/// Deletes the published export `name` of `spool`, if it is there. It is
/// renamed first, so an import that claims it at the same moment either has it
/// whole or does not find it.
fn retire(spool: &Path, name: &str) -> io::Result<()> {
    let retired = spool.join(RETIRED);
    remove_directory(&retired)?;
    absent_is_done(fs::rename(spool.join(name), &retired))?;
    remove_directory(&retired)
}

/// Takes the newest published export of `spool` for an import, or the one an
/// import was given before and did not finish. Returns where it is and whether
/// nothing on the disk is newer than it, `None` when there is none.
pub(super) fn claim(spool: &Path) -> io::Result<Option<(PathBuf, bool)>> {
    let claimed = spool.join(CLAIMED);
    let replaced = spool.join(REPLACED);
    for _ in 0..CLAIM_TRIES {
        let Some(published) = [FINAL, LIVE, OVERSIZED]
            .iter()
            .map(|name| spool.join(name))
            .find(|directory| directory.is_dir())
        else {
            break;
        };
        // The one claimed before is kept until the newer one took its place.
        remove_directory(&replaced)?;
        absent_is_done(fs::rename(&claimed, &replaced))?;
        match fs::rename(published, &claimed) {
            Ok(()) => {
                remove_directory(&replaced)?;
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                absent_is_done(fs::rename(&replaced, &claimed))?;
            }
            Err(error) => return Err(error),
        }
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

fn absent_is_done(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove_directory(path: &Path) -> io::Result<()> {
    absent_is_done(fs::remove_dir_all(path))
}

fn remove(path: &Path) -> io::Result<()> {
    absent_is_done(fs::remove_file(path))
}
