//! Pure git-repo detection (design `projects.md` → "Detection algorithm").
//!
//! Given a working directory, [`detect`] feels out git on that host and returns
//! a [`DetectedProject`] — the repository's identity (`git_common_dir`), its main
//! checkout, this work tree's root, whether this is a linked worktree, the
//! current branch, and the `origin` URL — or `None` when the directory is not a
//! git work tree. It shells out to `git` exactly as the design specifies; **every
//! step is non-fatal**: any failure (git absent, slow, a non-git directory)
//! yields `None` so a session still starts, just unregistered.
//!
//! [`project_id`] derives a project's stable id from its canonical
//! `git_common_dir` via FNV-1a — dependency-free and deterministic across
//! restarts, so the id need never be persisted (the path is the key, the id is a
//! collision-resistant short handle for the CLI).
//!
//! Requires **git >= 2.31** for `rev-parse --path-format=absolute`. On an older
//! git that flag errors, [`detect`] returns `Ok(None)`, and the directory is
//! simply left unregistered — consistent with the non-fatal contract, but no
//! project ever auto-registers on such a host until git is upgraded. To keep that
//! diagnosable rather than silent, the first time the flag fails inside a
//! confirmed work tree a one-time `warn!` fires (see `warn_git_too_old`); behavior
//! is unchanged.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use crate::runtime::SearchPath;
use crate::worktree::{canonical_or_original, redact_url_credentials, RepoHookLayer};

/// Derive a project's stable id from its canonical `git_common_dir`.
pub use pohunek_daemon_store::project_id;

/// Wall-clock bound on a single detection `git` call. Detection runs on the
/// session-start hot path, so a wedged/slow `git` must never block it: a call
/// that outlives this is terminated and treated as a failure (→ no project),
/// exactly like any other non-fatal detection failure. Generous enough that a
/// healthy `git` returning a path or branch name never trips it.
const DETECT_GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Poll interval while waiting on a detection `git` child to exit. Small enough
/// that a fast `git` returns promptly, large enough that the busy loop is
/// negligible against [`DETECT_GIT_TIMEOUT`]. Mirrors the worktree setup-script
/// poll discipline.
const DETECT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// A repository detected from a working directory.
///
/// Keyed (for the store) on [`Self::git_common_dir`]: the main checkout and every
/// linked worktree of one repository share it, so they collapse to one logical
/// project. All paths are canonical and absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedProject {
    /// The git common dir — the project's identity key (canonical, absolute).
    pub git_common_dir: PathBuf,
    /// The repository's main checkout (`checkout_path` for a non-linked work
    /// tree; the main worktree otherwise; the common dir for a bare repo).
    pub repo_root: PathBuf,
    /// This work tree's root (the directory `cwd` lives in, canonicalized).
    pub checkout_path: PathBuf,
    /// Whether `cwd` is inside a linked worktree rather than the main checkout.
    pub is_linked_worktree: bool,
    /// Whether the repository is bare (no working tree).
    pub is_bare: bool,
    /// The currently checked-out branch; `None` on a detached HEAD / mid-rebase.
    pub branch: Option<String>,
    /// The `origin` remote URL, credentials redacted; `None` when unset.
    pub origin_url: Option<String>,
}

/// Whether `cwd` is an existing directory that provably lies outside every git
/// repository: `git` itself reports "not a git repository" for it, no ancestor
/// holds a `.git` entry or the layout of a bare repository, and every probe
/// answered.
///
/// [`detect`] reports `None` for a failed, missing or timed-out `git` call as
/// well as for a directory outside every repository, so a caller that must not
/// act on a failed detection asks this function instead. Any probe error other
/// than "not found" answers `false`.
#[must_use]
pub(crate) fn confirmed_outside_repository(cwd: &Path, search_path: &SearchPath) -> bool {
    let Ok(canonical) = cwd.canonicalize() else {
        return false;
    };
    if !canonical.is_dir() || !git_reports_no_repository(&canonical, search_path) {
        return false;
    }
    canonical.ancestors().all(|directory| {
        let absent = |entry: &str| {
            matches!(
                directory.join(entry).symlink_metadata(),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            )
        };
        absent(".git") && (absent("HEAD") || absent("objects") || absent("refs"))
    })
}

/// What git's refusal says when `cwd` is in no repository.
const NO_REPOSITORY: &str = "not a git repository";

/// Whether `git` answered for `cwd` that it is not inside any repository: a
/// failed exit with git's "not a git repository" message, in the C locale. A
/// missing executable, a timeout or any other failure answers `false`.
fn git_reports_no_repository(cwd: &Path, search_path: &SearchPath) -> bool {
    git_complaint(cwd, search_path).is_some_and(|message| message.contains(NO_REPOSITORY))
}

/// Git's refusal to open a directory.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NotOpened {
    /// The first line of what git says.
    pub(crate) reason: String,
    /// The command git names to allow the directory, for another user's one.
    pub(crate) allow: Option<String>,
}

/// The start of the command git prints for a directory of another user.
const ALLOW_COMMAND: &str = "git config --global --add safe.directory ";

/// Why git does not open `cwd` although something is there, such as
/// `safe.bareRepository` or the ownership of the directory. `None` when git
/// opens it, sees no repository or cannot be asked.
pub(crate) fn why_git_does_not_open(cwd: &Path, search_path: &SearchPath) -> Option<NotOpened> {
    let message = git_complaint(cwd, search_path)?;
    if message.contains(NO_REPOSITORY) {
        return None;
    }
    let shown = |line: &str| -> String {
        line.trim()
            .chars()
            .filter(|character| !character.is_control())
            .collect()
    };
    let first = message.lines().find(|line| !line.trim().is_empty())?;
    Some(NotOpened {
        reason: shown(first),
        allow: message
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with(ALLOW_COMMAND))
            .map(shown),
    })
}

/// What git wrote, in the C locale, when its first question about `cwd` failed.
fn git_complaint(cwd: &Path, search_path: &SearchPath) -> Option<String> {
    let Ok(mut command) = crate::git::command(search_path) else {
        return None;
    };
    command
        .env("LC_ALL", "C")
        .args(RepoHookLayer::Skip.git_options())
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return None;
    };
    let Some(mut stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let reader = thread::spawn(move || {
        let mut out = String::new();
        let _ = stderr.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + DETECT_GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(DETECT_POLL_INTERVAL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };
    let message = reader.join().unwrap_or_default();
    (!status.success()).then_some(message)
}

/// Detect the project (if any) rooted at `cwd`, returning `Ok(None)` for a
/// non-git directory or any non-fatal detection failure.
///
/// Runs blocking `git` subprocesses; call it from `spawn_blocking`.
#[expect(
    clippy::unnecessary_wraps,
    reason = "every failure path returns Ok(None) today; the io::Result is the signature `detect_at` maps to the documented `project_detect_failed` error"
)]
pub(crate) fn detect(cwd: &Path, search_path: &SearchPath) -> io::Result<Option<DetectedProject>> {
    Ok(detect_inner(cwd, search_path, true))
}

/// Detect the repository paths and worktree state of `cwd` without spawning
/// extra `git` processes for branch or `origin` URL metadata.
///
/// Returns `(project, main_is_bare)` where `main_is_bare` is `Some(true)` when
/// `git worktree list --porcelain -z` proved the repository is bare, avoiding
/// a separate `rev-parse --is-bare-repository` spawn.
pub(crate) fn detect_policy(
    cwd: &Path,
    search_path: &SearchPath,
) -> Option<(DetectedProject, Option<bool>)> {
    detect_with_layout(cwd, search_path, false)
}

fn detect_inner(
    cwd: &Path,
    search_path: &SearchPath,
    include_metadata: bool,
) -> Option<DetectedProject> {
    detect_with_layout(cwd, search_path, include_metadata).map(|(project, _)| project)
}

/// What the single batched `rev-parse` reports for a work tree.
struct RevParsePaths {
    git_common_dir: PathBuf,
    is_linked_worktree: bool,
    checkout_path: PathBuf,
}

/// Query work-tree membership, common dir, git dir and toplevel in one `git`
/// subprocess. Returns `None` when the output does not have the exact four
/// lines (non-git dir, bare repo, git < 2.31, or a path containing a newline),
/// so the caller falls back to the separate probes.
fn rev_parse_paths(cwd: &Path, search_path: &SearchPath) -> Option<RevParsePaths> {
    let raw = git(
        cwd,
        &[
            "rev-parse",
            "--is-inside-work-tree",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
            "--show-toplevel",
        ],
        search_path,
    )?;
    let mut lines = raw.lines();
    let inside = lines.next()?;
    let common_dir = lines.next()?;
    let git_dir = lines.next()?;
    let toplevel = lines.next()?;
    if lines.next().is_some() || inside != "true" {
        return None;
    }
    let git_common_dir = canonical_or_original(Path::new(common_dir));
    let is_linked_worktree = canonical_or_original(Path::new(git_dir)) != git_common_dir;
    let checkout_path = canonical_or_original(Path::new(toplevel));
    Some(RevParsePaths {
        git_common_dir,
        is_linked_worktree,
        checkout_path,
    })
}

fn detect_with_layout(
    cwd: &Path,
    search_path: &SearchPath,
    include_metadata: bool,
) -> Option<(DetectedProject, Option<bool>)> {
    let paths = if let Some(paths) = rev_parse_paths(cwd, search_path) {
        paths
    } else {
        // Fallback for bare repos, non-git dirs, git < 2.31, or paths with
        // literal newlines: run the individual probes with the original order.
        let inside_work_tree = git(cwd, &["rev-parse", "--is-inside-work-tree"], search_path);
        if inside_work_tree.as_deref() != Some("true") {
            if git(cwd, &["rev-parse", "--is-bare-repository"], search_path).as_deref()
                == Some("true")
            {
                return detect_bare(cwd, search_path, include_metadata)
                    .map(|project| (project, Some(true)));
            }
            return None;
        }
        let Some(common_dir) = git(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            search_path,
        ) else {
            // Step 1 already confirmed a work tree (git is present and this is a repo),
            // yet `--path-format=absolute` failed: almost certainly git < 2.31, on which
            // no project ever auto-registers. Warn once so it is diagnosable; stay
            // non-fatal (return `None`, the session still starts).
            warn_git_too_old();
            return None;
        };
        let git_common_dir = canonical_or_original(Path::new(&common_dir));
        let git_dir = git(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
            search_path,
        )?;
        let is_linked_worktree = canonical_or_original(Path::new(&git_dir)) != git_common_dir;
        let toplevel = git(cwd, &["rev-parse", "--show-toplevel"], search_path)?;
        let checkout_path = canonical_or_original(Path::new(&toplevel));
        RevParsePaths {
            git_common_dir,
            is_linked_worktree,
            checkout_path,
        }
    };

    // For a linked worktree the authoritative main checkout is the first
    // `git worktree list --porcelain -z` entry (it always names the main
    // worktree, even for relocated/separate-git-dir layouts); fall back to the
    // common dir's parent (`.../repo/.git` → `.../repo`).
    let mut main_is_bare = None;
    let repo_root = if paths.is_linked_worktree {
        let listed = main_worktree(cwd, search_path);
        main_is_bare = listed.as_ref().map(|entry| entry.is_bare);
        listed
            .map(|entry| entry.path)
            .or_else(|| paths.git_common_dir.parent().map(Path::to_path_buf))
            .map_or_else(
                || paths.checkout_path.clone(),
                |root| canonical_or_original(&root),
            )
    } else {
        paths.checkout_path.clone()
    };

    let (branch, origin_url) = if include_metadata {
        (
            git(cwd, &["symbolic-ref", "--short", "HEAD"], search_path),
            origin_url(cwd, search_path),
        )
    } else {
        (None, None)
    };

    Some((
        DetectedProject {
            git_common_dir: paths.git_common_dir,
            repo_root,
            checkout_path: paths.checkout_path,
            is_linked_worktree: paths.is_linked_worktree,
            is_bare: false,
            branch,
            origin_url,
        },
        main_is_bare,
    ))
}

/// Detection for a bare repository (no working tree). The common dir is the
/// repository itself, so `repo_root` and `checkout_path` both point at it; the
/// `is_bare` flag tells the UI not to promise an in-place checkout.
fn detect_bare(
    cwd: &Path,
    search_path: &SearchPath,
    include_metadata: bool,
) -> Option<DetectedProject> {
    let Some(common_dir) = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        search_path,
    ) else {
        // Same too-old-git signal as in `detect`: `--is-bare-repository` answered
        // "true" (so git ran), but the absolute-path query failed. Warn once.
        warn_git_too_old();
        return None;
    };
    let git_common_dir = canonical_or_original(Path::new(&common_dir));
    let (branch, origin_url) = if include_metadata {
        (
            git(cwd, &["symbolic-ref", "--short", "HEAD"], search_path),
            origin_url(cwd, search_path),
        )
    } else {
        (None, None)
    };
    Some(DetectedProject {
        repo_root: git_common_dir.clone(),
        checkout_path: git_common_dir.clone(),
        is_linked_worktree: false,
        is_bare: true,
        branch,
        origin_url,
        git_common_dir,
    })
}

/// The `origin` remote URL with any embedded credentials redacted.
fn origin_url(cwd: &Path, search_path: &SearchPath) -> Option<String> {
    git(cwd, &["remote", "get-url", "origin"], search_path).map(|url| redact_url_credentials(&url))
}

struct MainWorktree {
    path: PathBuf,
    is_bare: bool,
}

/// The main worktree's path and bareness from `git worktree list --porcelain -z`
/// (its first entry), or `None` if the command fails or is empty.
fn main_worktree(cwd: &Path, search_path: &SearchPath) -> Option<MainWorktree> {
    // `-z` makes the output NUL-delimited and, crucially, emits paths VERBATIM:
    // non-`-z` porcelain C-quotes any path containing a newline/tab/quote (wraps
    // it in `"…"` with backslash escapes), which would corrupt repo_root for an
    // exotically-named checkout. A filesystem path can never contain a NUL, so
    // splitting on NUL is unambiguous; the first `worktree ` field is the main
    // worktree. (The project *key* comes from rev-parse, not this listing, so
    // this only ever affects the derived repo_root/label, never the identity.)
    let listing = git(cwd, &["worktree", "list", "--porcelain", "-z"], search_path)?;
    let mut fields = listing.split('\0');
    let path = fields.find_map(|field| field.strip_prefix("worktree "))?;
    let mut is_bare = false;
    for field in fields {
        if field.is_empty() {
            break;
        }
        if field == "bare" {
            is_bare = true;
            break;
        }
    }
    Some(MainWorktree {
        path: PathBuf::from(path),
        is_bare,
    })
}

/// Warn — at most once per process — that git's `--path-format=absolute` query
/// failed inside a confirmed git repository, which almost always means git is
/// older than 2.31 (the flag's introduction). On such a host no project ever
/// auto-registers, and without this the failure is silent (detection just keeps
/// returning `None`, indistinguishable from a non-git directory). The one-time
/// guard keeps it off the per-session hot path's log while still making a too-old
/// git diagnosable; it never changes behavior — detection stays non-fatal.
fn warn_git_too_old() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if WARNED
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        warn!(
            "git `rev-parse --path-format=absolute` failed inside a git work tree; \
             git is likely older than 2.31 — projects will not auto-register on this \
             host until git is upgraded (detection stays non-fatal; sessions still start)"
        );
    }
}

/// Run `git -C <cwd> <args>` bounded by [`DETECT_GIT_TIMEOUT`], returning trimmed
/// stdout on a zero exit and `None` on any failure (see [`run_bounded`]). Shared
/// with [`crate::project`] so `project show`'s live `git worktree list` is bound
/// by the same hot-path discipline as detection.
///
/// Detection reads any directory a caller names, including a checkout whose
/// content the session distrusts, so it runs with the hook directory and the
/// fsmonitor hook off ([`RepoHookLayer::Skip`]). Its read-only queries fire no
/// hook event and apply no filter, so a configured hook or filter driver
/// cannot run either.
pub(crate) fn git(cwd: &Path, args: &[&str], search_path: &SearchPath) -> Option<String> {
    let mut command = crate::git::command(search_path).ok()?;
    command
        .args(RepoHookLayer::Skip.git_options())
        .arg("-C")
        .arg(cwd)
        .args(args);
    run_bounded(command, DETECT_GIT_TIMEOUT)
}

/// Spawn `command` and return its trimmed stdout on a zero exit within `timeout`,
/// else `None` (spawn error, non-zero exit, empty output, timeout, or a drain
/// I/O error). Forces `stdin`/`stderr` closed and `stdout` piped.
///
/// stdout is drained on a **dedicated reader thread** that runs concurrently with
/// the wait loop, so a child that writes more than the OS pipe buffer (~64 KiB on
/// Linux) — `git worktree list --porcelain` grows with the worktree count and can
/// exceed it on a busy repo — can never block on its write and wedge the wait into
/// the timeout. On timeout the child is killed (the detection commands do not fork,
/// so the direct kill leaves nothing behind — no process-group dance, no `unsafe`),
/// which closes the pipe and lets the reader finish; the reader is then joined.
fn run_bounded(mut command: Command, timeout: Duration) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| debug!(error = %err, "failed to spawn detection subprocess"))
        .ok()?;

    // Take the pipe and drain it on its own thread; reading concurrently with the
    // wait is what prevents the fill-the-pipe deadlock.
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    debug!("detection subprocess timed out; terminated");
                    let _ = child.kill();
                    let _ = child.wait();
                    // The kill closed the write end; the reader now hits EOF and
                    // exits, so this join cannot hang on a runaway child.
                    let _ = reader.join();
                    return None;
                }
                thread::sleep(DETECT_POLL_INTERVAL);
            }
            Err(err) => {
                debug!(error = %err, "failed to wait on detection subprocess");
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };

    // The child has exited, so its write end is closed and the reader returns
    // promptly; a panicked reader (it cannot panic here) degrades to empty.
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        return None;
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::{detect, run_bounded};

    /// A fresh directory that is removed when the test's thread ends.
    fn unique_dir(tag: &str) -> PathBuf {
        crate::test_support::thread_scoped_dir(&format!("pohunek-detect-{tag}-"))
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let output = pohunek_test_support::git::command()
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_stdout(dir: &Path, args: &[&str]) -> String {
        let output = pohunek_test_support::git::command()
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Init a repo on branch `main` with one commit, returning its dir.
    fn init_repo(tag: &str) -> PathBuf {
        let dir = unique_dir(tag);
        let init = pohunek_test_support::git::command()
            .args(["-c", "init.defaultBranch=main", "init", "-q"])
            .arg(&dir)
            .output()
            .expect("git init");
        assert!(init.status.success(), "git init failed");
        git_ok(&dir, &["config", "user.email", "test@example.com"]);
        git_ok(&dir, &["config", "user.name", "Test"]);
        git_ok(&dir, &["config", "commit.gpgsign", "false"]);
        fs::write(dir.join("README.md"), "init\n").expect("write README");
        git_ok(&dir, &["add", "."]);
        git_ok(&dir, &["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn detects_main_checkout() {
        let repo = init_repo("main-checkout");
        let project = detect(&repo, &crate::runtime::SearchPath::process())
            .expect("detect ok")
            .expect("a project");

        assert!(!project.is_linked_worktree, "main checkout is not linked");
        assert!(!project.is_bare);
        assert_eq!(project.branch.as_deref(), Some("main"));
        assert_eq!(
            project.git_common_dir,
            fs::canonicalize(repo.join(".git")).expect("canonical .git")
        );
        let canonical_repo = fs::canonicalize(&repo).expect("canonical repo");
        assert_eq!(project.repo_root, canonical_repo);
        assert_eq!(project.checkout_path, canonical_repo);
    }

    #[test]
    fn detects_linked_worktree_sharing_the_common_dir() {
        let repo = init_repo("linked-main");
        let worktree = unique_dir("linked-wt").join("checkout");
        git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feature",
                worktree.to_str().expect("utf8 path"),
            ],
        );

        let main = detect(&repo, &crate::runtime::SearchPath::process())
            .expect("detect main")
            .expect("main project");
        let linked = detect(&worktree, &crate::runtime::SearchPath::process())
            .expect("detect linked")
            .expect("linked project");

        assert!(linked.is_linked_worktree, "the worktree must be linked");
        assert!(!main.is_linked_worktree);
        // Both share one identity key — the whole point of the design.
        assert_eq!(
            linked.git_common_dir, main.git_common_dir,
            "main and worktree must collapse to one project key"
        );
        assert_eq!(linked.branch.as_deref(), Some("feature"));
        // repo_root points back at the main checkout; checkout_path is this tree.
        assert_eq!(linked.repo_root, main.repo_root);
        assert_eq!(
            linked.checkout_path,
            fs::canonicalize(&worktree).expect("canonical worktree")
        );
    }

    #[test]
    fn non_git_directory_is_no_project() {
        let dir = unique_dir("non-git");
        assert!(
            detect(&dir, &crate::runtime::SearchPath::process())
                .expect("detect ok")
                .is_none(),
            "a plain directory is not a project"
        );
    }

    #[test]
    fn detached_head_has_no_branch_but_is_a_project() {
        let repo = init_repo("detached");
        let head = git_stdout(&repo, &["rev-parse", "HEAD"]);
        git_ok(&repo, &["checkout", "-q", "--detach", &head]);

        let project = detect(&repo, &crate::runtime::SearchPath::process())
            .expect("detect ok")
            .expect("a project");
        assert_eq!(project.branch, None, "detached HEAD has no branch");
        assert!(!project.is_linked_worktree);
    }

    #[test]
    fn symlinked_cwd_canonicalizes_to_the_same_key() {
        let repo = init_repo("symlink");
        let link = unique_dir("symlink-link").join("alias");
        std::os::unix::fs::symlink(&repo, &link).expect("create symlink");

        let direct = detect(&repo, &crate::runtime::SearchPath::process())
            .expect("detect direct")
            .expect("project");
        let via_link = detect(&link, &crate::runtime::SearchPath::process())
            .expect("detect via link")
            .expect("project");

        assert_eq!(
            direct.git_common_dir, via_link.git_common_dir,
            "a symlinked path must resolve to the same project key"
        );
        assert_eq!(direct.repo_root, via_link.repo_root);
    }

    #[test]
    fn detects_bare_repository() {
        let parent = unique_dir("bare");
        let bare = parent.join("repo.git");
        let init = pohunek_test_support::git::command()
            .args(["-c", "init.defaultBranch=main", "init", "--bare", "-q"])
            .arg(&bare)
            .output()
            .expect("git init --bare");
        assert!(init.status.success(), "git init --bare failed");

        let project = detect(&bare, &crate::runtime::SearchPath::process())
            .expect("detect ok")
            .expect("a bare project");
        assert!(project.is_bare, "a bare repo must be flagged");
        assert_eq!(
            project.git_common_dir,
            fs::canonicalize(&bare).expect("canonical bare repo")
        );
        // No working tree: repo_root falls back to the repository itself.
        assert_eq!(project.repo_root, project.git_common_dir);
    }

    #[test]
    fn run_bounded_drains_output_larger_than_the_pipe_buffer() {
        // Regression for the drain-after-exit deadlock: a child that writes far
        // more than the ~64 KiB OS pipe buffer must still complete, because the
        // reader thread drains stdout concurrently with the wait — it must NOT
        // stall into the timeout and return None (which is what `git worktree
        // list --porcelain` on a busy repo would have done before the fix).
        let mut cmd = pohunek_test_support::process_env::command("sh");
        cmd.arg("-c").arg("yes pohunek | head -c 200000");
        let out = run_bounded(cmd, Duration::from_secs(10)).expect("large output drains, not None");
        assert!(
            out.len() > 65536,
            "must drain past the pipe buffer; got {} bytes",
            out.len()
        );
    }

    #[test]
    fn run_bounded_times_out_and_kills_a_slow_child() {
        // A wedged subprocess must be bounded by the timeout and killed, not
        // waited on — detection runs on the session-start hot path.
        //
        // Spawn `sleep` DIRECTLY (no `sh -c`): `run_bounded` kills the child and
        // joins the stdout reader, which only unblocks once the pipe's write end
        // is closed. A shell wrapper can fork the real command (dash on CI does),
        // so killing the shell would orphan `sleep` holding the pipe and the
        // reader would block for the full 30s. The direct child IS `sleep`, so the
        // kill closes the pipe at once — matching how `run_bounded` is really used
        // (it execs `git` directly, never through a shell).
        let mut cmd = pohunek_test_support::process_env::command("sleep");
        cmd.arg("30");
        let start = Instant::now();
        let out = run_bounded(cmd, Duration::from_millis(200));
        assert!(out.is_none(), "a timed-out call yields None");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "must return promptly after the timeout, not wait for the child"
        );
    }
}
