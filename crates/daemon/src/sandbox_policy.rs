//! Whether a repository requires its sessions to run in a sandbox: the owner's
//! setting on the project record, or `.pohunek/sandbox.toml` in a checkout or a
//! commit of the repository. Either one requires it and no file lifts it; only
//! the owner's `off` sets both aside. A policy file that cannot be read as one
//! refuses the launch.

// Rust guideline compliant 2026-12-23

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use protocol::{ErrorClass, ProtocolError, SANDBOX_REQUIRED_CODE};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use crate::project::detect::{project_id, DetectedProject};
use crate::project::{detect_at, ProjectManager};
use crate::runtime::SearchPath;
use crate::store::{ProjectSandbox, Store};

/// The directory of the policy file, from the root of a checkout.
const DIRECTORY: &str = ".pohunek";
/// The policy file inside [`DIRECTORY`].
const FILE: &str = "sandbox.toml";
/// Above this a policy file is refused unread.
const MAX_BYTES: u64 = 4096;

/// What `.pohunek/sandbox.toml` may say.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    #[serde(default)]
    required: bool,
}

/// The repository a launch is about to work on.
#[derive(Debug)]
pub(crate) struct Subject<'a> {
    /// The directory the launch works in or starts from.
    pub(crate) directory: &'a Path,
    /// The project id the launch already knows, whose record counts even when
    /// the directory no longer resolves to it.
    pub(crate) project_id: Option<&'a str>,
    /// The branches and commits the launch may start from, beside `HEAD`.
    pub(crate) revisions: &'a [String],
}

/// The project that requires a sandbox for `subject`, as the reference
/// `project set` takes, or `None`.
///
/// Runs git and reads files; call it off the async runtime. A repository whose
/// file refuses a launch is recorded as a project, as a start would record it,
/// so the owner can name it.
///
/// # Errors
///
/// Returns `sandbox_required` for a policy file that cannot be read as one, and
/// the errors of the project store and of git detection.
pub(crate) fn requires(
    projects: Option<&ProjectManager>,
    subject: &Subject<'_>,
    search_path: &SearchPath,
) -> Result<Option<String>, ProtocolError> {
    let record_of = |id: &str| match projects {
        Some(projects) => projects.find_by_id(id),
        None => Ok(None),
    };
    if let Some(record) = subject.project_id.map(record_of).transpose()?.flatten() {
        match record.sandbox {
            Some(ProjectSandbox::Off) => return Ok(None),
            Some(ProjectSandbox::Required) => return Ok(Some(record.id())),
            None => {}
        }
    }
    let Some(detected) = detect_at(subject.directory, search_path)? else {
        return requires_without_git(projects, subject.directory);
    };
    let id = project_id(&detected.git_common_dir);
    let record = record_of(&id)?;
    if let Some(record) = &record {
        match record.sandbox {
            Some(ProjectSandbox::Off) => return Ok(None),
            Some(ProjectSandbox::Required) => return Ok(Some(id)),
            None => {}
        }
    }
    let default = record
        .as_ref()
        .and_then(|record| record.default_base_branch.as_ref());
    let revisions: Vec<&String> = subject.revisions.iter().chain(default).collect();
    if !files_require(&detected, &revisions, search_path)? {
        return Ok(None);
    }
    if let (Some(projects), None) = (projects, record) {
        projects.register(&detected, false)?;
    }
    Ok(Some(id))
}

/// Whether a policy file of the checkouts or commits of `detected` requires a
/// sandbox.
fn files_require(
    detected: &DetectedProject,
    revisions: &[&String],
    search_path: &SearchPath,
) -> Result<bool, ProtocolError> {
    let mut checkouts: Vec<&PathBuf> = vec![&detected.checkout_path];
    if detected.repo_root != detected.checkout_path {
        checkouts.push(&detected.repo_root);
    }
    let git = crate::git::executable(search_path).map_err(git_failed)?;
    for checkout in checkouts {
        if !detected.is_bare && checkout_requires(checkout)? {
            return Ok(true);
        }
        if commit_requires(&git, checkout, "HEAD")? {
            return Ok(true);
        }
    }
    for revision in revisions {
        // A branch may be known only as the one `origin` has.
        for name in [
            (*revision).clone(),
            format!("refs/remotes/origin/{revision}"),
        ] {
            if commit_requires(&git, &detected.checkout_path, &name)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// [`requires`] where git names no repository, which it also does when it
/// refuses one: the nearest directory that holds `.git` is taken for its root.
fn requires_without_git(
    projects: Option<&ProjectManager>,
    directory: &Path,
) -> Result<Option<String>, ProtocolError> {
    let directory = std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let root = directory
        .ancestors()
        .find(|ancestor| ancestor.join(".git").symlink_metadata().is_ok());
    let record = match (projects, root) {
        (Some(projects), Some(root)) => projects
            .list(&[])?
            .into_iter()
            .find(|project| project.repo_root == root),
        _ => None,
    };
    if let Some(record) = &record {
        if record.sandbox_waived {
            return Ok(None);
        }
        if record.sandbox_required {
            return Ok(Some(record.id.clone()));
        }
    }
    let required = checkout_requires(root.unwrap_or(&directory))?;
    Ok(required.then(|| record.map_or_else(|| "<project>".to_owned(), |record| record.id)))
}

/// Whether the policy file in the working tree at `checkout` requires a
/// sandbox. No link below `checkout` is followed.
///
/// # Errors
///
/// Returns `sandbox_required` for a file that cannot be read as a policy.
fn checkout_requires(checkout: &Path) -> Result<bool, ProtocolError> {
    let path = checkout.join(DIRECTORY).join(FILE);
    match read_in_checkout(checkout) {
        Ok(None) => Ok(false),
        Ok(Some(content)) => parse(&content, &path.display().to_string()),
        Err(error) => Err(unreadable(&path.display().to_string(), &error.to_string())),
    }
}

fn read_in_checkout(checkout: &Path) -> io::Result<Option<Vec<u8>>> {
    let absent = |error: rustix::io::Errno| {
        if error == rustix::io::Errno::NOENT {
            Ok(None)
        } else {
            Err(io::Error::from(error))
        }
    };
    let flags = OFlags::RDONLY | OFlags::CLOEXEC;
    let root = match rustix::fs::open(checkout, flags | OFlags::DIRECTORY, Mode::empty()) {
        Ok(root) => root,
        Err(rustix::io::Errno::NOTDIR) => return Ok(None),
        Err(error) => return absent(error),
    };
    let flags = flags | OFlags::NOFOLLOW;
    let directory =
        match rustix::fs::openat(&root, DIRECTORY, flags | OFlags::DIRECTORY, Mode::empty()) {
            Ok(directory) => directory,
            // A link or a file stands there. Without a policy file behind it,
            // there is no policy to read.
            Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                return match checkout.join(DIRECTORY).join(FILE).symlink_metadata() {
                    Ok(_) => Err(io::Error::other("its directory is a link")),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        Ok(None)
                    }
                    Err(error) => Err(error),
                };
            }
            Err(error) => return absent(error),
        };
    let flags = flags | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = match rustix::fs::openat(&directory, FILE, flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(error) => return absent(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("it is not a regular file"));
    }
    let mut content = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut content)?;
    Ok(Some(content))
}

/// Refuses a host checkout of the commit `revision` names when that commit
/// requires a sandbox, before anything of it is written or run.
///
/// # Errors
///
/// Returns `sandbox_required`, and the errors of [`commit_requires`].
pub(crate) fn refuse_required_commit(
    store: &Store,
    project: Option<&str>,
    repository: &Path,
    revision: &str,
    search_path: &SearchPath,
) -> Result<(), ProtocolError> {
    if let Some(project) = project {
        let records = store.load_projects().map_err(|error| {
            ProtocolError::new(
                ErrorClass::Runtime,
                "store_error",
                format!("cannot read the project records: {error}"),
                None,
            )
        })?;
        let waived = records
            .iter()
            .any(|record| record.id() == project && record.sandbox == Some(ProjectSandbox::Off));
        if waived {
            return Ok(());
        }
    }
    let project = project.unwrap_or("<project>");
    let git = crate::git::executable(search_path).map_err(git_failed)?;
    if commit_requires(&git, repository, revision)? {
        return Err(required(
            "the commit this session would check out requires a sandbox",
            &format!("start it with --sandbox, or {}", way_out(project)),
        ));
    }
    Ok(())
}

/// The step that lets the sessions of `project` run without a sandbox.
pub(crate) fn way_out(project: &str) -> String {
    format!("run `pohunek project set {project} --sandbox off`")
}

/// The refusal of a launch on the host that needs a sandbox.
pub(crate) fn required(message: &str, remedy: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_REQUIRED_CODE,
        message,
        Some(remedy.to_owned()),
    )
}

/// Whether the policy file of the commit `revision` names requires a sandbox.
/// A revision that names no commit requires nothing.
///
/// # Errors
///
/// Returns `sandbox_required` for a file that cannot be read as a policy, and
/// `git_failed` when git cannot run or read the commit.
fn commit_requires(git: &Path, repository: &Path, revision: &str) -> Result<bool, ProtocolError> {
    let named = format!("{revision}^{{commit}}");
    let Some(commit) = run(
        git,
        repository,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &named,
        ],
    )?
    else {
        return Ok(false);
    };
    let commit = String::from_utf8_lossy(&commit).trim().to_owned();
    let path = format!("{DIRECTORY}/{FILE}");
    let place = format!("{path} of {revision}");
    let Some((mode, _)) = entry_of(git, repository, &commit, DIRECTORY)? else {
        return Ok(false);
    };
    // A link, a file or a submodule there holds no policy of this commit.
    if mode != "040000" {
        return Ok(false);
    }
    let Some((mode, object)) = entry_of(git, repository, &commit, &path)? else {
        return Ok(false);
    };
    if mode != "100644" && mode != "100755" {
        return Err(unreadable(&place, "it is not a regular file"));
    }
    let size = run(git, repository, &["cat-file", "-s", &object])?
        .and_then(|size| String::from_utf8_lossy(&size).trim().parse::<u64>().ok())
        .ok_or_else(|| unreadable(&place, "git cannot tell its size"))?;
    if size > MAX_BYTES {
        return Err(unreadable(&place, "it is too large"));
    }
    let content = run(git, repository, &["cat-file", "blob", &object])?
        .ok_or_else(|| unreadable(&place, "git cannot read it"))?;
    parse(&content, &place)
}

/// The mode and object of `path` in the tree of `commit`.
fn entry_of(
    git: &Path,
    repository: &Path,
    commit: &str,
    path: &str,
) -> Result<Option<(String, String)>, ProtocolError> {
    let listed = run(
        git,
        repository,
        &["ls-tree", "--full-tree", commit, "--", path],
    )?
    .ok_or_else(|| git_failed(format!("git cannot read the tree of {commit}")))?;
    let listed = String::from_utf8_lossy(&listed);
    let mut fields = listed.split_whitespace();
    let entry = fields.next().zip(fields.nth(1));
    Ok(entry.map(|(mode, object)| (mode.to_owned(), object.to_owned())))
}

/// What git prints for `arguments` in `repository`, or `None` when it refuses.
fn run(
    git: &Path,
    repository: &Path,
    arguments: &[&str],
) -> Result<Option<Vec<u8>>, ProtocolError> {
    let output = crate::git::command_of(git)
        // A replacement ref must not stand for the commit that is checked out.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| git_failed(format!("git cannot run: {error}")))?;
    Ok(output.status.success().then_some(output.stdout))
}

fn parse(content: &[u8], place: &str) -> Result<bool, ProtocolError> {
    if u64::try_from(content.len()).unwrap_or(u64::MAX) > MAX_BYTES {
        return Err(unreadable(place, "it is too large"));
    }
    let text = std::str::from_utf8(content)
        .map_err(|error| unreadable(place, &format!("it is not UTF-8: {error}")))?;
    let file: PolicyFile =
        toml::from_str(text).map_err(|error| unreadable(place, error.message()))?;
    Ok(file.required)
}

fn unreadable(place: &str, why: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_REQUIRED_CODE,
        format!(
            "cannot read the sandbox policy {}: {}",
            place.escape_debug(),
            why.escape_debug()
        ),
        Some("make it a small file that says `required = true`, or remove it".to_owned()),
    )
}

fn git_failed(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorClass::Runtime, "git_failed", message.into(), None)
}
