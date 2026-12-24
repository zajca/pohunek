//! The lock on a repository's `worktrees/` admin directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use super::{
    canonical_or_original, git_capture, output_failure_message, run_output_bounded_then, GitScope,
    OutputPolicy, GIT_COMMAND_TIMEOUT,
};

/// Poll interval while waiting for another worktree operation on the same
/// repository. Short because the holder is a local `git worktree` command that
/// finishes in tens of milliseconds, and every queued operation pays this
/// latency once per handoff.
const ADMIN_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Locks guarding a repository's `worktrees/` admin directory, keyed by the
/// canonical git common dir.
///
/// `git worktree add` creates `worktrees/<name>/` and fills it file by file
/// (`commondir`, `gitdir`, a null-oid `HEAD` placeholder, ...). A concurrent
/// `add` scans every sibling entry to check branch and path uniqueness, and a
/// concurrent `prune` deletes entries it judges stale, so either can observe or
/// destroy a half-written entry (`fatal: failed to read
/// .git/worktrees/<name>/commondir`). A `git fetch` reads every entry's `HEAD`
/// in its connectivity check and fails on the placeholder. Git has no lock for
/// this: the commands that write the directory hold the lock exclusively, a
/// fetch holds it shared. Entries are one small `Arc` per repository the daemon
/// has touched and live for the process lifetime.
///
/// Both kinds of holder share the single [`GIT_COMMAND_TIMEOUT`] budget for
/// waiting, so the lock couples them in both directions: a fetch waits behind
/// an add or prune (and the add's `post-checkout` hook), and an add, remove or
/// prune waits behind an in-flight fetch, for up to that budget each. A wait
/// that runs out is reported like the operation's own failure. The git command
/// that follows a granted lock has its own [`GIT_COMMAND_TIMEOUT`], and so
/// does the `git rev-parse --git-common-dir` lookup that finds the lock. One
/// locked operation therefore takes up to three times that bound (lookup, lock
/// wait, command); a fetch also runs a few unlocked git steps, each with its
/// own bound.
static ADMIN_LOCKS: Mutex<Option<HashMap<PathBuf, Arc<AdminLock>>>> = Mutex::new(None);

/// The lock of one repository's `worktrees/` admin directory.
#[derive(Default)]
pub(crate) struct AdminLock {
    pub(super) rw: RwLock<()>,
    /// Exclusive requests that are waiting. Shared requests hold back while it
    /// is non-zero, so a steady stream of fetches cannot starve an add, a remove
    /// or a prune.
    pub(super) writers_waiting: AtomicUsize,
    /// Shared requests that are waiting; lets a test observe that a fetch is
    /// parked on the lock.
    #[cfg(test)]
    pub(super) readers_waiting: AtomicUsize,
}

/// The lock guarding the `worktrees/` admin directory of the repository that
/// `repo` (any checkout, linked worktree or bare repo path) belongs to.
///
/// Every spelling of one repository resolves to the same lock; distinct
/// repositories get distinct locks and so never wait on each other.
pub(crate) fn admin_lock(repo: &Path, git: &GitScope) -> Result<Arc<AdminLock>, String> {
    let common_dir = git_capture(
        repo,
        git,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let key = canonical_or_original(Path::new(&common_dir));
    // The registry guards only the map insert; a poisoned map is still intact.
    let mut registry = ADMIN_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    let lock = registry
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_default();
    Ok(Arc::clone(lock))
}

/// Take `lock` exclusively, waiting at most `timeout` for the holders to finish.
///
/// The wait is bounded like every other git step: the holders are themselves
/// bound by [`GIT_COMMAND_TIMEOUT`], so a stuck sibling cannot pin this blocking
/// thread forever. The lock protects no data, so a poisoned lock (a panicking
/// holder) is still usable.
pub(crate) fn lock_within(
    lock: &AdminLock,
    timeout: Duration,
) -> Result<RwLockWriteGuard<'_, ()>, String> {
    let _waiting = Waiting::register(&lock.writers_waiting);
    acquire_within(timeout, || lock.rw.try_write())
}

/// Counts one waiting request for as long as it lives.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn register(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Take `lock` shared, waiting at most `timeout` for an exclusive holder or
/// waiter to finish; see [`lock_within`].
pub(crate) fn share_within(
    lock: &AdminLock,
    timeout: Duration,
) -> Result<RwLockReadGuard<'_, ()>, String> {
    #[cfg(test)]
    let _waiting = Waiting::register(&lock.readers_waiting);
    acquire_within(timeout, || {
        if lock.writers_waiting.load(Ordering::SeqCst) > 0 {
            return Err(TryLockError::WouldBlock);
        }
        lock.rw.try_read()
    })
}

/// Poll `try_take` until it yields a guard or `timeout` elapses.
fn acquire_within<G>(
    timeout: Duration,
    mut try_take: impl FnMut() -> Result<G, TryLockError<G>>,
) -> Result<G, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match try_take() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out after {timeout:?} waiting for another worktree operation \
                         on the same repository"
                    ));
                }
                thread::sleep(ADMIN_LOCK_POLL_INTERVAL);
            }
        }
    }
}

/// Run a git command that rewrites `repo`'s `worktrees/` admin directory while
/// holding that repository's [`admin_lock`]. The command keeps its own
/// [`GIT_COMMAND_TIMEOUT`]; the lock wait is bounded by the same value.
pub(crate) fn run_admin_command(repo: &Path, git: &GitScope, cmd: Command) -> Result<(), String> {
    run_admin_command_within(repo, git, cmd, GIT_COMMAND_TIMEOUT)
}

/// [`run_admin_command`] with an explicit bound on the lock wait.
///
/// The lock is held from before git is spawned until git has exited: the admin
/// entry is complete once the process is gone (hooks run inside it), so reading
/// its output afterwards needs no lock.
pub(super) fn run_admin_command_within(
    repo: &Path,
    git: &GitScope,
    cmd: Command,
    lock_timeout: Duration,
) -> Result<(), String> {
    let lock = admin_lock(repo, git)?;
    let guard = lock_within(&lock, lock_timeout)?;
    let output = run_output_bounded_then(
        cmd,
        GIT_COMMAND_TIMEOUT,
        OutputPolicy::StatusOnly,
        move || drop(guard),
    )?;
    if output.status.success() {
        return Ok(());
    }
    Err(output_failure_message(&output))
}
