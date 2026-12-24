//! Whether a repository requires its sessions to run in a sandbox: the owner's
//! setting on the project record, or `.pohunek/sandbox.toml` in a checkout or a
//! commit of the repository. Either one requires it and no file lifts it; only
//! the owner's `off` sets both aside. A policy file that cannot be read as one
//! refuses the launch.
//!
//! Git reads here against one deadline. A revision the launch has not checked
//! out is read without the network, and one whose objects are missing has no
//! policy known.

// Rust guideline compliant 2026-12-23

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use protocol::{ErrorClass, ProtocolError, SANDBOX_REQUIRED_CODE};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use crate::project::detect::{project_id, DetectedProject};
use crate::project::{detect_at, ProjectManager};
use crate::runtime::SearchPath;
use crate::store::{ProjectSandbox, Store};
use crate::worktree::{shell_word, LazyFetch, RepositoryObject, RepositoryReader};

/// The directory of the policy file, from the root of a checkout.
const DIRECTORY: &str = ".pohunek";
/// The policy file inside [`DIRECTORY`].
const FILE: &str = "sandbox.toml";
/// Above this a policy file is refused unread.
const MAX_BYTES: u64 = 4096;
/// How long all the git reads of one check have.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A `.git` file and a `commondir` file name one path.
const MAX_POINTER_BYTES: u64 = 8192;
/// What opens a directory that is only walked through. Linux has a handle for
/// that, which needs no right to list the directory.
#[cfg(any(target_os = "linux", target_os = "android"))]
const WALK: OFlags = OFlags::PATH;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const WALK: OFlags = OFlags::RDONLY;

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
    /// Whether a repository whose file refuses is recorded as a project. Only
    /// a refused launch records one; a question about it writes nothing.
    pub(crate) record: bool,
}

/// Who requires a sandbox, which decides the step that sets it aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Requirer {
    /// A recorded project, by its id.
    Project(String),
    /// A directory whose `.git` git reads no repository from.
    Unread(PathBuf),
    /// A repository that has no project record.
    Unrecorded(PathBuf),
    /// A directory in no repository that holds the policy file itself.
    Loose(PathBuf),
}

/// Who requires a sandbox for `subject`, or `None`.
///
/// The owner's `off` counts only for the project the directory belongs to. A
/// project the caller names can add a requirement and never lifts one.
///
/// Runs git and reads files; call it off the async runtime. With
/// [`Subject::record`], a repository whose file refuses is recorded as a
/// project, as a start would record it, so the owner can name it.
///
/// # Errors
///
/// Returns `sandbox_required` for a policy file that cannot be read as one, and
/// the errors of the project store and of git.
pub(crate) fn requires(
    projects: Option<&ProjectManager>,
    subject: &Subject<'_>,
    search_path: &SearchPath,
) -> Result<Option<Requirer>, ProtocolError> {
    let record_of = |id: &str| match projects {
        Some(projects) => projects.find_by_id(id),
        None => Ok(None),
    };
    if let Some(record) = subject.project_id.map(record_of).transpose()?.flatten() {
        if record.sandbox == Some(ProjectSandbox::Required) {
            return Ok(Some(Requirer::Project(record.id())));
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
            Some(ProjectSandbox::Required) => return Ok(Some(Requirer::Project(id))),
            None => {}
        }
    }
    let default = record
        .as_ref()
        .and_then(|record| record.default_base_branch.as_ref());
    let revisions: Vec<&String> = subject.revisions.iter().chain(default).collect();
    let found = files_require(&detected, &revisions, search_path);
    if matches!(found, Ok(false)) {
        return Ok(None);
    }
    let recorded = match (projects, record) {
        (Some(projects), None) if subject.record => {
            projects.register(&detected, false)?;
            true
        }
        (_, record) => record.is_some(),
    };
    let requirer = if recorded {
        Requirer::Project(id)
    } else {
        Requirer::Unrecorded(detected.repo_root)
    };
    match found {
        Ok(_) => Ok(Some(requirer)),
        Err(error) => Err(or_way_out(error, &requirer)),
    }
}

/// Whether the hooks the repository of `directory` carries are set aside,
/// because it requires a sandbox and hooks run on the host. A policy that
/// cannot be read sets them aside too.
///
/// Runs git and reads files; call it off the async runtime.
pub(crate) fn sets_hooks_aside(
    store: &Arc<Store>,
    project: Option<&str>,
    directory: &Path,
    search_path: &SearchPath,
) -> bool {
    let projects = ProjectManager::new(Arc::clone(store));
    let subject = Subject {
        directory,
        project_id: project,
        revisions: &[],
        record: false,
    };
    !matches!(requires(Some(&projects), &subject, search_path), Ok(None))
}

/// `error` with the owner's way past a policy that cannot be read.
fn or_way_out(mut error: ProtocolError, requirer: &Requirer) -> ProtocolError {
    let step = way_out(requirer);
    error.recover = Some(match error.recover {
        Some(repair) => format!("{repair}, or {step}"),
        None => step,
    });
    error
}

/// Whether a policy file of the checkouts or commits of `detected` requires a
/// sandbox.
fn files_require(
    detected: &DetectedProject,
    revisions: &[&String],
    search_path: &SearchPath,
) -> Result<bool, ProtocolError> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let checkout = &detected.checkout_path;
    if !detected.is_bare && checkout_requires(checkout)? {
        return Ok(true);
    }
    let commits = Commits::new(checkout, search_path, deadline, LazyFetch::Never);
    // A bare repository has nothing checked out.
    let head = if detected.is_bare {
        Missing::Passed
    } else {
        Missing::Refused
    };
    if commits.require("HEAD", head)? {
        return Ok(true);
    }
    if main_requires(detected, &commits)? {
        return Ok(true);
    }
    for revision in revisions {
        // A branch may be known only as the one `origin` has.
        for name in [
            (*revision).clone(),
            format!("refs/remotes/origin/{revision}"),
        ] {
            if commits.require(&name, Missing::Passed)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether the main worktree of a linked worktree requires a sandbox. A bare
/// repository has none. What cannot be read there refuses nothing, but for a
/// policy file that the main `HEAD` is known to hold: `commits` reads that
/// `HEAD` through the worktree, also where git names no folder of the main
/// worktree, as for a separate git directory or a submodule.
fn main_requires(detected: &DetectedProject, commits: &Commits) -> Result<bool, ProtocolError> {
    let main = &detected.repo_root;
    if *main == detected.checkout_path || commits.of_a_bare_repository(&detected.git_common_dir) {
        return Ok(false);
    }
    if let Ok(Some(content)) = read_in_checkout(main) {
        let path = main.join(DIRECTORY).join(FILE);
        if parse(&content, &path.display().to_string())? {
            return Ok(true);
        }
    }
    commits.require("main-worktree/HEAD", Missing::RefusedWhereListed)
}

/// [`requires`] where git names no repository, which it also does when it
/// refuses one: the nearest directory that holds `.git` is taken for its root,
/// and a `.git` file is followed to the repository it belongs to.
fn requires_without_git(
    projects: Option<&ProjectManager>,
    directory: &Path,
) -> Result<Option<Requirer>, ProtocolError> {
    let directory = std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let root = directory
        .ancestors()
        .find(|ancestor| ancestor.join(".git").symlink_metadata().is_ok());
    let Some(root) = root else {
        let required = checkout_requires(&directory)?;
        return Ok(required.then_some(Requirer::Loose(directory)));
    };
    let common = common_directory(root);
    let main = common
        .as_deref()
        .filter(|common| common.file_name().is_some_and(|name| name == ".git"))
        .and_then(Path::parent);
    let id = common.as_deref().map(project_id);
    let record = match projects {
        Some(projects) => projects.list(&[])?.into_iter().find(|project| {
            Some(&project.id) == id.as_ref()
                || project.repo_root == root
                || Some(project.repo_root.as_path()) == main
        }),
        None => None,
    };
    if let Some(record) = &record {
        if record.sandbox_waived {
            return Ok(None);
        }
        if record.sandbox_required {
            return Ok(Some(Requirer::Project(record.id.clone())));
        }
    }
    let mut required = checkout_requires(root)?;
    if let Some(main) = main.filter(|main| *main != root) {
        required = required || checkout_requires(main)?;
    }
    Ok(required.then(|| {
        record.map_or_else(
            || Requirer::Unread(root.to_path_buf()),
            |record| Requirer::Project(record.id),
        )
    }))
}

/// The common git directory of the checkout at `root`, read from its files: a
/// linked worktree's `.git` names its git directory, whose `commondir` names
/// the repository's.
fn common_directory(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return std::fs::canonicalize(dot_git).ok();
    }
    let pointer = read_pointer(&dot_git)?;
    let git_dir = root.join(pointer.strip_prefix("gitdir:")?.trim_start());
    let common = match read_pointer(&git_dir.join("commondir")) {
        Some(common) => git_dir.join(common),
        None => git_dir,
    };
    std::fs::canonicalize(common).ok()
}

/// The one line of a small regular file.
fn read_pointer(path: &Path) -> Option<String> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut content = String::new();
    file.take(MAX_POINTER_BYTES)
        .read_to_string(&mut content)
        .ok()?;
    let line = content.trim_end_matches(['\r', '\n']);
    (!line.is_empty()).then(|| line.to_owned())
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
    // Without a handle on the directory, the file can still be known to be
    // absent.
    let unopened =
        |error: rustix::io::Errno| match checkout.join(DIRECTORY).join(FILE).symlink_metadata() {
            Err(found)
                if matches!(
                    found.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            _ => Err(io::Error::from(error)),
        };
    let flags = WALK | OFlags::CLOEXEC;
    let root = match rustix::fs::open(checkout, flags | OFlags::DIRECTORY, Mode::empty()) {
        Ok(root) => root,
        Err(rustix::io::Errno::NOTDIR) => return Ok(None),
        Err(rustix::io::Errno::ACCESS) => return unopened(rustix::io::Errno::ACCESS),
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
            Err(rustix::io::Errno::ACCESS) => return unopened(rustix::io::Errno::ACCESS),
            Err(error) => return absent(error),
        };
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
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
/// Returns `sandbox_required`, and `git_failed` when git cannot read the commit.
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
    let requirer = project.map_or_else(
        || Requirer::Unrecorded(repository.to_path_buf()),
        |project| Requirer::Project(project.to_owned()),
    );
    // The checkout fetches what it lacks, so this read may as well.
    let deadline = Instant::now() + READ_TIMEOUT;
    let commits = Commits::new(repository, search_path, deadline, LazyFetch::Allow);
    let found = commits
        .require(revision, Missing::Refused)
        .map_err(|error| or_way_out(error, &requirer))?;
    if found {
        return Err(required(
            "the commit this session would check out requires a sandbox",
            &way_out(&requirer),
        ));
    }
    Ok(())
}

/// The step that lets the sessions of a repository run without a sandbox.
pub(crate) fn way_out(requirer: &Requirer) -> String {
    let word = |path: &Path| shell_word(&path.to_string_lossy());
    match requirer {
        Requirer::Project(id) => format!("run `pohunek project set {id} --sandbox off`"),
        Requirer::Unread(root) => format!(
            "make git read the repository, `git -C {} status` says why it does not, \
             and try again",
            word(root)
        ),
        Requirer::Unrecorded(root) => format!(
            "add the repository with `pohunek project add {}` and try again",
            word(root)
        ),
        Requirer::Loose(directory) => format!(
            "run `rm {}`, or make the directory a repository with `git init {}`",
            word(&directory.join(DIRECTORY).join(FILE)),
            word(directory)
        ),
    }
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

/// What an object that is not in the repository means for the revision read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// The revision is being checked out, so whatever cannot be read of it
    /// refuses.
    Refused,
    /// A policy file that the revision's tree lists is refused when its
    /// content is not here; anything else that is missing requires nothing.
    RefusedWhereListed,
    /// The revision has no policy known.
    Passed,
}

/// The committed policy files of one repository.
struct Commits {
    repository: PathBuf,
    reader: RepositoryReader,
    deadline: Instant,
}

impl Commits {
    fn new(
        repository: &Path,
        search_path: &SearchPath,
        deadline: Instant,
        lazy_fetch: LazyFetch,
    ) -> Self {
        Self {
            repository: repository.to_path_buf(),
            reader: RepositoryReader::new(repository, search_path, deadline, lazy_fetch),
            deadline,
        }
    }

    /// Whether git says that the repository at `common_dir` is bare. It is
    /// asked of that directory alone, which looks at no other worktree. One
    /// that git does not answer for is not taken for bare: its main worktree
    /// is read as of any other.
    fn of_a_bare_repository(&self, common_dir: &Path) -> bool {
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(common_dir);
        let answer = self.reader.run(
            &[
                git_dir.as_os_str(),
                OsStr::new("rev-parse"),
                OsStr::new("--is-bare-repository"),
            ],
            None,
        );
        answer.is_ok_and(|answer| answer.trim_ascii() == b"true")
    }

    /// Whether the policy file of the commit `revision` names requires a
    /// sandbox. A revision that names no commit requires nothing; `missing`
    /// says what one that lacks an object requires.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_required` for a file that cannot be read as a policy,
    /// and `git_failed` when git cannot run or read a checked out commit, or
    /// the deadline passed.
    fn require(&self, revision: &str, missing: Missing) -> Result<bool, ProtocolError> {
        let checked_out = missing == Missing::Refused;
        let named = [format!("{revision}^{{commit}}")];
        let found = self.reader.objects(&named).map_err(git_failed)?;
        let Some(RepositoryObject::Found { id: commit, .. }) = found.into_iter().next() else {
            return Ok(false);
        };
        let path = format!("{DIRECTORY}/{FILE}");
        let place = format!("{path} of {revision}");
        let Some(Some((mode, _))) = self.read(self.entry(&commit, DIRECTORY), checked_out)? else {
            return Ok(false);
        };
        // A link, a file or a submodule there holds no policy of this commit.
        if mode != "040000" {
            return Ok(false);
        }
        let Some(Some((mode, object))) = self.read(self.entry(&commit, &path), checked_out)? else {
            return Ok(false);
        };
        if mode != "100644" && mode != "100755" {
            return Err(unreadable(&place, "it is not a regular file"));
        }
        let size = self
            .reader
            .run(&["--no-replace-objects", "cat-file", "-s", &object], None);
        // The entry is there and its content is not, as in a partial clone.
        if size.is_err() && missing != Missing::Passed && Instant::now() < self.deadline {
            let fetch = format!(
                "run `git -C {} show {}` to fetch it",
                shell_word(&self.repository.to_string_lossy()),
                shell_word(&format!("{revision}:{path}"))
            );
            let mut error = unreadable(&place, "git has no copy of it here");
            error.recover = Some(fetch);
            return Err(error);
        }
        let Some(size) = self.read(size, checked_out)? else {
            return Ok(false);
        };
        let size = String::from_utf8_lossy(&size)
            .trim()
            .parse::<u64>()
            .map_err(|_unparsed| unreadable(&place, "git cannot tell its size"))?;
        if size > MAX_BYTES {
            return Err(unreadable(&place, "it is too large"));
        }
        let content = self
            .reader
            .run(&["--no-replace-objects", "cat-file", "blob", &object], None);
        let Some(content) = self.read(content, checked_out)? else {
            return Ok(false);
        };
        parse(&content, &place)
    }

    /// The mode and object of `path` in the tree of `commit`.
    fn entry(&self, commit: &str, path: &str) -> Result<Option<(String, String)>, String> {
        // A replacement ref must not stand for the commit that is checked out.
        let listed = self.reader.run(
            &[
                "--no-replace-objects",
                "ls-tree",
                "--full-tree",
                commit,
                "--",
                path,
            ],
            None,
        )?;
        let listed = String::from_utf8_lossy(&listed);
        let mut fields = listed.split_whitespace();
        let entry = fields.next().zip(fields.nth(1));
        Ok(entry.map(|(mode, object)| (mode.to_owned(), object.to_owned())))
    }

    /// What git read, or `None` for an object a commit that is not checked out
    /// does not have here.
    fn read<T>(
        &self,
        result: Result<T, String>,
        checked_out: bool,
    ) -> Result<Option<T>, ProtocolError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(_) if !checked_out && Instant::now() < self.deadline => Ok(None),
            Err(error) => Err(git_failed(error)),
        }
    }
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
    let message = format!(
        "cannot check the repository for a sandbox policy: {}",
        message.into()
    );
    ProtocolError::new(ErrorClass::Runtime, "git_failed", message, None)
}
