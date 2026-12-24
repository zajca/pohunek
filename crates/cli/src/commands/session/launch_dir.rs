//! Which directory and target `session new` sends to the daemon.

// Rust guideline compliant 2026-12-23

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::NewArgs;
use crate::client::Client;
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::is_local_host;

/// A connection with the request deadline `--request-timeout-ms` asks for.
pub(in crate::commands) async fn connect_for_new(
    host: &str,
    paths: &Paths,
    args: &NewArgs,
) -> Result<Client, CliError> {
    match args.request_timeout_ms {
        Some(timeout_ms) => {
            Client::connect_with_request_timeout(
                host,
                paths,
                Duration::from_millis(u64::from(timeout_ms)),
            )
            .await
        }
        None => Client::connect(host, paths).await,
    }
}

/// Prepare the `session new` args for the target host (design Decision 1).
///
/// A requested `--cwd` is checked before any connection: it conflicts with
/// `--branch` (the session runs in its worktree), a remote one must be absolute
/// (the path is read on that host), and a local relative one is made absolute
/// against the CLI's own directory. Without `--cwd`, a local start that names
/// neither `--project` nor `--repo` sends the root of the git work tree around the
/// CLI's directory (the directory itself outside a work tree) so the daemon
/// auto-detects the project we are standing in. A remote start sends
/// no default path and requires a `--project` reference (or `--repo` for
/// first-introduction), failing fast before any connection is dialed.
pub(in crate::commands) fn prepare_new_args(
    host: &str,
    args: NewArgs,
) -> Result<NewArgs, CliError> {
    let remote = !is_local_host(host);
    if remote && args.project.is_none() && args.repo.is_none() {
        return Err(CliError::RemoteTargetRequired);
    }
    let cwd = match args.cwd {
        Some(_) if args.branch.is_some() => return Err(CliError::CwdWithWorktree),
        Some(cwd) if cwd.is_absolute() => Some(cwd),
        Some(cwd) if remote => return Err(CliError::RemoteCwdNotAbsolute { cwd }),
        Some(cwd) => Some(std::env::current_dir()?.join(cwd)),
        None if !remote && args.project.is_none() && args.repo.is_none() => {
            Some(implicit_launch_dir(&std::env::current_dir()?))
        }
        None => None,
    };
    Ok(NewArgs { cwd, ..args })
}

/// Longest the work-tree root lookup of [`implicit_launch_dir`] may take: an
/// unresponsive git must not stall a session start that does not need it.
const IMPLICIT_ROOT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll interval while waiting for the work-tree root lookup to finish.
const IMPLICIT_ROOT_LOOKUP_POLL: Duration = Duration::from_millis(10);

/// The directory a local start without `--cwd` runs in: the root of the git
/// work tree around `dir`, so standing in a subdirectory still starts the
/// session at the checkout root, or `dir` itself outside any work tree.
///
/// A lookup that fails for any other reason (git missing, too slow, refusing
/// the directory) warns on stderr and starts the session in `dir`.
fn implicit_launch_dir(dir: &Path) -> PathBuf {
    match work_tree_root(dir) {
        Ok(Some(root)) => root,
        Ok(None) => dir.to_path_buf(),
        Err(reason) => {
            eprintln!(
                "pohunek: warning: could not find the git work tree root of {} ({reason}); \
                 the session starts in that directory",
                dir.display()
            );
            dir.to_path_buf()
        }
    }
}

/// `git rev-parse --show-toplevel` in `dir`, canonicalized.
///
/// `Ok(None)` when `dir` is outside a work tree; `Err` with the reason when git
/// cannot be run, exceeds [`IMPLICIT_ROOT_LOOKUP_TIMEOUT`], or fails otherwise.
fn work_tree_root(dir: &Path) -> Result<Option<PathBuf>, String> {
    let mut command = std::process::Command::new("git");
    // `GIT_*` variables (`GIT_DIR`, `GIT_WORK_TREE`, ...) redirect git away from
    // the directory it is asked about; only the ceiling, which limits where it
    // looks, is kept. The C locale makes its messages stable.
    for (name, _) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        if name_text.starts_with("GIT_") && name_text != GIT_CEILING_VARIABLE {
            command.env_remove(&name);
        }
    }
    let mut child = command
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot run git: {error}"))?;
    let deadline = std::time::Instant::now() + IMPLICIT_ROOT_LOOKUP_TIMEOUT;
    let status = loop {
        match child.try_wait().map_err(|error| format!("git: {error}"))? {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("git did not answer in time".to_owned());
            }
            None => std::thread::sleep(IMPLICIT_ROOT_LOOKUP_POLL),
        }
    };
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        std::io::Read::read_to_string(&mut stdout, &mut output)
            .map_err(|error| format!("git output: {error}"))?;
    }
    let mut diagnostics = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut stderr, &mut diagnostics);
    }
    if !status.success() {
        if NOT_A_WORK_TREE_MESSAGES
            .iter()
            .any(|message| diagnostics.contains(message))
        {
            return Ok(None);
        }
        return Err(format!("git: {}", diagnostics.trim()));
    }
    let root = PathBuf::from(output.trim());
    if root.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(root.canonicalize().unwrap_or(root)))
}

/// Git variable that bounds the upward search for a repository.
const GIT_CEILING_VARIABLE: &str = "GIT_CEILING_DIRECTORIES";

/// What git prints (in the C locale) for a directory outside any work tree: no
/// repository at all, or a bare repository.
const NOT_A_WORK_TREE_MESSAGES: [&str; 2] = ["not a git repository", "must be run in a work tree"];
