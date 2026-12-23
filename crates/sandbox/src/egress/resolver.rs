//! The resolver file an egress process reads: a copy in a directory of its own,
//! renewed while the session runs.
//!
//! A change of network replaces the host's file by a rename, which a jail that
//! was given the file does not see. It is given the directory of the copy
//! instead, read-only, and a rename there is seen.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// The host's resolver file, often a link into a directory that changes at run
/// time.
pub(crate) const RESOLVER_FILE: &str = "/etc/resolv.conf";
/// Name of the copy, as the jail's `/etc` shows it.
const COPY: &str = "resolv.conf";
/// How often the host's file is compared with the copy.
const LOOK: Duration = Duration::from_millis(500);
/// Longest resolver file that is read.
const MAX_BYTES: u64 = 64 * 1024;

/// Keeps the copy like the host's file until it is dropped.
#[derive(Debug)]
pub(crate) struct Follower {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Follower {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Makes the copy of `source` in `directory`, which must exist, and keeps it
/// like the source.
///
/// # Errors
///
/// Returns the error of the first copy.
pub(crate) fn follow(source: PathBuf, directory: PathBuf) -> io::Result<Follower> {
    copy(&source, &directory)?;
    let (stop, stopped) = mpsc::channel::<()>();
    let thread = thread::Builder::new().spawn(move || {
        let mut failing = false;
        while stopped.recv_timeout(LOOK) == Err(RecvTimeoutError::Timeout) {
            // A file that is being replaced is read at the next look, so
            // the copy stays and a failure that lasts is said once.
            let looked = copy(&source, &directory);
            if let (Err(error), false) = (&looked, failing) {
                let _ = writeln!(
                    io::stderr(),
                    "pohunek-sandbox: the resolver file {} cannot be copied: {error}",
                    source.display()
                );
            }
            failing = looked.is_err();
        }
    })?;
    Ok(Follower {
        stop: Some(stop),
        thread: Some(thread),
    })
}

/// Makes the copy say what the source says, by a rename, and removes it when
/// there is no source.
fn copy(source: &Path, directory: &Path) -> io::Result<()> {
    let target = directory.join(COPY);
    let mut content = Vec::new();
    match fs::File::open(source) {
        Ok(file) => {
            file.take(MAX_BYTES + 1).read_to_end(&mut content)?;
            // A cut file could end in the middle of an address.
            if content.len() as u64 > MAX_BYTES {
                return Err(io::Error::other("it is too large"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match fs::remove_file(target) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        Err(error) => return Err(error),
    }
    if fs::read(&target).is_ok_and(|current| current == content) {
        return Ok(());
    }
    let written = directory.join("resolv.new");
    fs::write(&written, &content)?;
    fs::rename(written, target)
}
