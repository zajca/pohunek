//! The hold a test takes of the copy of one file.
//!
//! A copy that waits lets a scenario see what a stalled copy costs: the part
//! it belongs to is given up on, the build goes on, and what the copy left is
//! taken away. Only a build with the `test-util` feature has this: a release
//! build copies without a hold.

// Rust guideline compliant 2026-12-25

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The hold of the copy of one file.
#[derive(Debug)]
pub struct Hold {
    /// The file whose copy waits.
    path: PathBuf,
    /// How long the copy waits before it goes on by itself.
    after: Duration,
    /// Whether the copy may go on.
    released: Mutex<bool>,
    /// Wakes the copy that waits.
    wake: Condvar,
}

/// The hold that is armed, if one is.
static ARMED: OnceLock<Mutex<Option<Arc<Hold>>>> = OnceLock::new();

impl Hold {
    /// Arms the hold of the copy of `path`, which waits `after` at the most.
    ///
    /// # Panics
    ///
    /// Panics when a hold is armed already: two scenarios that hold a copy at
    /// the same time would each wait for the other, and neither would see
    /// what it holds.
    #[must_use]
    pub fn of(path: &Path, after: Duration) -> Arc<Self> {
        let hold = Arc::new(Self {
            path: path.to_path_buf(),
            after,
            released: Mutex::new(false),
            wake: Condvar::new(),
        });
        let mut armed = armed().lock().expect("the hold of a copy is free");
        assert!(armed.is_none(), "the copy of another file is held already");
        *armed = Some(Arc::clone(&hold));
        hold
    }

    /// Lets the held copy go. A copy that was let go twice goes on once.
    pub fn release(&self) {
        let mut released = self.released.lock().expect("the hold of a copy is free");
        *released = true;
        self.wake.notify_all();
    }
}

/// The hold that is armed, if one is.
fn armed() -> &'static Mutex<Option<Arc<Hold>>> {
    ARMED.get_or_init(|| Mutex::new(None))
}

/// Waits for the hold of the copy of `path`, when one is armed for it.
///
/// The copy of another file goes on as it is: the hold is of one file, so
/// that a scenario cannot hold the copy of another scenario's file.
pub fn wait(path: &Path) {
    let hold = {
        let mut armed = armed().lock().expect("the hold of a copy is free");
        match armed.as_ref() {
            Some(hold) if hold.path == path => armed.take(),
            _ => None,
        }
    };
    let Some(hold) = hold else {
        return;
    };
    let mut released = hold.released.lock().expect("the hold of a copy is free");
    let until = Instant::now() + hold.after;
    while !*released {
        let now = Instant::now();
        if now >= until {
            // The copy goes on by itself: the hold does not keep it longer
            // than it said.
            *released = true;
            break;
        }
        let (waited, timeout) = hold
            .wake
            .wait_timeout(released, until - now)
            .expect("the hold of a copy is free");
        released = waited;
        if timeout.timed_out() {
            *released = true;
            break;
        }
    }
}
