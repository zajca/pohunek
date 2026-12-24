//! What leaves the guest when its program ended: the new commits first, then a
//! snapshot of the working tree, so that a snapshot that cannot be made never
//! holds back commits.
//!
//! It is a program of its own, which the first process runs and ends at its
//! deadline. The repository is the guest's: nothing here protects against it,
//! the host's import does.

// Rust guideline compliant 2026-12-24

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use pohunek_sandbox::import::GONE_WITH_MEMORY;
use pohunek_sandbox::import::{stream, Header, EXPORT_DEADLINE, EXPORT_FINAL, EXPORT_LIVE};
use pohunek_sandbox::VsockPort;

use crate::machine::{dial, GIT, GUEST_PATH};

/// The index a snapshot is built in, apart from the program's own. Each export
/// has its own, so one that was killed leaves no lock in the way of the next.
const INDEX_PREFIX: &str = "/run/pohunek-export-index-";
/// Where the objects of exports go: the export runs as the guest's root, and
/// what it writes must not land in the user's repository.
const OBJECTS: &str = "/var/pohunek-export-objects";
/// Most left-out folders a header names.
const MAX_LEFT_OUT: usize = 256;
/// Longest path of one, in bytes.
const MAX_PATH_BYTES: usize = 1024;
/// Longest reason a header gives.
const MAX_REASON_BYTES: usize = 1024;
/// Who a snapshot is committed as for an owner who set no name or address:
/// git refuses an empty one, and nothing set later would reach the export. The
/// commits of the program take no part in this.
const SNAPSHOT_NAME: &str = "Pohunek sandbox";
const SNAPSHOT_EMAIL: &str = "sandbox@pohunek.invalid";
/// Most repositories below the checkout one export looks at.
const MAX_REPOSITORIES: usize = 512;
/// Most commits of one repository that are looked up in the checkout.
const MAX_LOOKED_UP: usize = 1024;
/// Deepest one of them may lie inside others.
const MAX_REPOSITORY_DEPTH: usize = 16;
/// What the name of a folder gets when a bound above kept it from being judged.
const BEYOND_BOUND: &str = " (not looked at: too many repositories, too deep, or out of time)";
/// How long into an export repositories are still judged: the rest of
/// [`EXPORT_DEADLINE`] is for sending the snapshot.
const JUDGING: std::time::Duration = EXPORT_DEADLINE.checked_div(2).expect("two is not zero");
/// Where a clone keeps the repositories of its submodules.
const MODULES: &str = "modules";
/// Where it keeps what belongs to each of its linked worktrees.
const WORKTREES: &str = "worktrees";
/// Where the guest keeps files in its memory.
// hermetic-allowed: #2933 directories of the guest, not of this host
const IN_MEMORY: [&str; 3] = ["/tmp", "/run", "/dev/shm"];
/// The schemes of a remote on another computer.
const NETWORK_SCHEMES: [&str; 4] = ["http", "https", "ssh", "git"];
/// Starts of a reflog entry under which a commit arrived from elsewhere or was
/// only checked out.
const ARRIVALS: [&str; 3] = ["checkout:", "clone:", "fetch"];
/// Times a snapshot is tried: a repository can appear while it is made.
const SNAPSHOT_TRIES: usize = 2;

/// The folders `git add` is told to pass over, and the commit pointers it has
/// to be given back.
type PassedOver = (Vec<OsString>, Vec<(OsString, String)>);

/// What one export has seen of the repositories below the checkout.
#[derive(Default)]
struct Judged {
    /// The commit pointers the session was given.
    given: BTreeSet<String>,
    /// The git directories looked at.
    seen: BTreeSet<PathBuf>,
    /// The folders of linked worktrees that have been looked at.
    walked: BTreeSet<PathBuf>,
    /// The names of the linked worktrees, and of what only their folders of
    /// `.git` hold, that did not come out.
    worktrees: Vec<OsString>,
    /// The commit of the checkout whose history the export carries.
    carried: String,
    /// Whether a bound has kept one from being looked at.
    bounded: bool,
}

/// What the export works on.
pub(crate) struct Work {
    /// The clone.
    pub(crate) repository: PathBuf,
    /// The commit the session started from.
    pub(crate) base: String,
    /// The second commit the seed holds, when it has one.
    pub(crate) extra: Option<String>,
    /// Who the snapshot is committed as.
    pub(crate) author_name: String,
    /// Their address.
    pub(crate) author_email: String,
    /// The index of this export.
    pub(crate) index: String,
    /// When the session first started, in seconds since 1970.
    pub(crate) started: u64,
    /// When judging repositories ends.
    pub(crate) judge_until: Instant,
    /// The byte that says why this export is made.
    pub(crate) kind: u8,
    /// The newest request made before it started; zero for the final one.
    pub(crate) request: u32,
}

impl Work {
    /// Sends the commits, then the snapshot.
    pub(crate) fn export(&self) -> io::Result<()> {
        // Those of an earlier export are of no use.
        match fs::remove_dir_all(OBJECTS) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fs::create_dir_all(OBJECTS)?;
        let head = self.line(&["rev-parse", "--verify", "HEAD^{commit}"]);
        let commits = match &head {
            Ok(head) => Header {
                tip: (*head != self.base).then(|| head.clone()),
                unexported_refs: self.holds_more()?,
                ..Header::default()
            },
            Err(error) => failed(error),
        };
        let excluded: Vec<&str> = std::iter::once(self.base.as_str())
            .chain(self.extra.as_deref())
            .collect();
        // One connection: the host stores the two as one export.
        let mut to_host = dial(VsockPort::Git)?;
        to_host.write_all(&[self.kind])?;
        to_host.write_all(&self.request.to_le_bytes())?;
        self.send(&mut to_host, &commits, &excluded)?;
        let Ok(head) = head else {
            return Ok(());
        };
        let snapshot = match self.snapshot(&head) {
            Ok(header) => header,
            Err(error) => failed(&error),
        };
        self.send(&mut to_host, &snapshot, &[head.as_str()])
    }

    /// Whether some commit of the repository is reached by no exported one.
    fn holds_more(&self) -> io::Result<bool> {
        let mut arguments = vec!["rev-list", "--count", "--all", "--not", "HEAD", &self.base];
        arguments.extend(self.extra.as_deref());
        // A file of the checkout can have the name of a revision.
        arguments.push("--");
        Ok(self.line(&arguments)? != "0")
    }

    /// A commit of the working tree on `head`, when it differs: tracked files,
    /// also those added although they are ignored, and untracked ones that are
    /// not ignored, without any folder that holds a repository of its own.
    fn snapshot(&self, head: &str) -> io::Result<Header> {
        let mut tried = 0;
        loop {
            let nested = self.nested()?;
            match self.tree_without(head, &nested) {
                Ok(tree) => {
                    let mut header = self.named(head, &nested)?;
                    if tree != self.line(&["rev-parse", &format!("{head}^{{tree}}")])? {
                        let commit = self.commit(&tree, head)?;
                        header.tip = Some(commit);
                    }
                    return Ok(header);
                }
                Err(error) => {
                    tried += 1;
                    if tried == SNAPSHOT_TRIES {
                        return Err(error);
                    }
                }
            }
        }
    }

    /// A commit of `tree` on `head` with the date of `head`, so the same
    /// files give the same commit however often they are exported.
    fn commit(&self, tree: &str, head: &str) -> io::Result<String> {
        let date = self.line(&["show", "--no-patch", "--format=%cI", head])?;
        let or_fixed = |own: &str, fixed: &str| {
            if own.trim().is_empty() {
                fixed.to_owned()
            } else {
                own.to_owned()
            }
        };
        let name = or_fixed(&self.author_name, SNAPSHOT_NAME);
        let email = or_fixed(&self.author_email, SNAPSHOT_EMAIL);
        let output = checked(
            self.git()
                .env("GIT_AUTHOR_NAME", &name)
                .env("GIT_AUTHOR_EMAIL", &email)
                .env("GIT_COMMITTER_NAME", &name)
                .env("GIT_COMMITTER_EMAIL", &email)
                .env("GIT_AUTHOR_DATE", &date)
                .env("GIT_COMMITTER_DATE", &date)
                .args(["commit-tree", tree, "-p", head, "-m"])
                .arg("Uncommitted changes of the sandbox")
                .stderr(Stdio::piped())
                .output()?,
        )?;
        Ok(String::from_utf8_lossy(&output).trim().to_owned())
    }

    fn tree_without(&self, head: &str, nested: &[OsString]) -> io::Result<String> {
        match fs::remove_file(&self.index) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        succeed(
            self.git()
                .env("GIT_INDEX_FILE", &self.index)
                .args(["read-tree", head]),
        )?;
        let (excluded, ignored) = self.passed_over(head, nested)?;
        let mut paths = b".\0".to_vec();
        for folder in &excluded {
            paths.extend_from_slice(b":(top,exclude,literal)");
            paths.extend_from_slice(folder.as_bytes());
            paths.push(0);
        }
        let mut add = self
            .git()
            .env("GIT_INDEX_FILE", &self.index)
            .args(["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut input) = add.stdin.take() {
            input.write_all(&paths)?;
        }
        checked(add.wait_with_output()?)?;
        self.add_staged_ignored(head, nested)?;
        // Git adds the move of a tracked submodule also where it is ignored.
        for (path, hash) in ignored {
            let mut entry = OsString::from(format!("160000,{hash},"));
            entry.push(path);
            succeed(
                self.git()
                    .env("GIT_INDEX_FILE", &self.index)
                    .args(["update-index", "--add", "--cacheinfo"])
                    .arg(entry),
            )?;
        }
        let tree = checked(
            self.git()
                .env("GIT_INDEX_FILE", &self.index)
                .arg("write-tree")
                .stderr(Stdio::piped())
                .output()?,
        )?;
        Ok(String::from_utf8_lossy(&tree).trim().to_owned())
    }

    /// Adds to the snapshot's index the ignored files that the program's index
    /// tracks: `git add -A` passes over one that `HEAD` does not have. Those
    /// below a folder of `nested` are named with it.
    fn add_staged_ignored(&self, head: &str, nested: &[OsString]) -> io::Result<()> {
        let links = self.pointers(head)?;
        let listed = checked(
            self.git()
                .args(["ls-files", "--stage", "-z"])
                .args(["--cached", "--ignored", "--exclude-standard"])
                .stderr(Stdio::piped())
                .output()?,
        )?;
        let mut paths = BTreeSet::new();
        for entry in listed.split(|byte| *byte == 0) {
            let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
                continue;
            };
            let path = Path::new(OsStr::from_bytes(&entry[tab + 1..]));
            // A commit pointer is no file, and git refuses a path below one,
            // below a link or with nothing there.
            let beyond = links.iter().any(|(link, _)| path.starts_with(link))
                || path.ancestors().skip(1).any(|parent| {
                    !parent.as_os_str().is_empty()
                        && fs::symlink_metadata(self.repository.join(parent))
                            .map_or(true, |metadata| !metadata.is_dir())
                });
            if !entry.starts_with(b"160000 ")
                && !beyond
                && !nested.iter().any(|folder| path.starts_with(folder))
                && fs::symlink_metadata(self.repository.join(path))
                    .is_ok_and(|metadata| metadata.is_file() || metadata.is_symlink())
            {
                paths.insert(path.as_os_str().as_bytes());
            }
        }
        if paths.is_empty() {
            return Ok(());
        }
        let mut add = self
            .git()
            .env("GIT_INDEX_FILE", &self.index)
            .args(["--literal-pathspecs", "add", "--force"])
            .args(["--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut input) = add.stdin.take() {
            for path in paths {
                input.write_all(path)?;
                input.write_all(&[0])?;
            }
        }
        checked(add.wait_with_output()?)?;
        Ok(())
    }

    /// The folders of `nested` that `git add` has to be told to pass over, and
    /// the commit pointers of `head` among the ignored ones. It passes over an
    /// ignored folder and one below a commit pointer by itself, and fails when
    /// it is told about either.
    fn passed_over(&self, head: &str, nested: &[OsString]) -> io::Result<PassedOver> {
        let links = self.pointers(head)?;
        let candidates: Vec<&OsString> = nested
            .iter()
            .filter(|folder| {
                !links
                    .iter()
                    .any(|(link, _)| *folder != link && Path::new(folder).starts_with(link))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(PassedOver::default());
        }
        let mut check = self
            .git()
            .env("GIT_INDEX_FILE", &self.index)
            // Also an ignored folder that the index knows.
            .args(["check-ignore", "--no-index", "--stdin", "-z"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut input) = check.stdin.take() {
            for folder in &candidates {
                input.write_all(folder.as_bytes())?;
                input.write_all(&[0])?;
            }
        }
        let output = check.wait_with_output()?;
        // One says that none of them is ignored.
        if output.status.code() != Some(1) && !output.status.success() {
            checked(output.clone())?;
        }
        let ignored: BTreeSet<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
        let excluded = candidates
            .into_iter()
            .filter(|folder| !ignored.contains(folder.as_bytes()))
            .cloned()
            .collect();
        let kept = links
            .into_iter()
            .filter(|(path, _)| ignored.contains(path.as_bytes()))
            .collect();
        Ok((excluded, kept))
    }

    /// Every folder below the root that has a `.git` entry, relative to it.
    fn nested(&self) -> io::Result<Vec<OsString>> {
        repositories_below(&self.repository)
    }

    /// A header that names what of the repositories below the checkout the
    /// owner would miss: a folder of `nested` that holds work, one of a commit
    /// pointer that holds files and no repository, and a repository under
    /// `.git/modules` with commits no folder leads to. Nothing that is ignored
    /// anyway is named.
    fn named(&self, head: &str, nested: &[OsString]) -> io::Result<Header> {
        let mut judged = Judged {
            carried: head.to_owned(),
            ..Judged::default()
        };
        for commit in std::iter::once(&self.base).chain(self.extra.as_ref()) {
            let links = self.pointers(commit)?;
            judged.given.extend(links.into_iter().map(|(_, hash)| hash));
        }
        let links = self.pointers(head)?;
        let mut left = Vec::new();
        for folder in nested {
            let ignored = self
                .git()
                .args(["check-ignore", "--quiet", "--"])
                .arg(folder)
                .status()?
                .success();
            if ignored {
                continue;
            }
            let pointer = links.iter().find(|(path, _)| path == folder);
            let bounded = std::mem::take(&mut judged.bounded);
            let holds = pointer.is_none_or(|(_, hash)| {
                let inside = self.repository.join(folder);
                self.holds_work(&inside, Some(hash), 1, &mut judged)
            });
            if holds {
                let mut name = folder.clone();
                if judged.bounded {
                    name.push(BEYOND_BOUND);
                }
                left.push(name);
            }
            judged.bounded |= bounded;
        }
        // Git passes over what is written where a submodule was not set up.
        for (path, _) in &links {
            if !nested.contains(path) && holds_files(&self.repository.join(path)) {
                left.push(path.clone());
            }
        }
        let modules = self.repository.join(".git").join(MODULES);
        self.judge_modules(
            &modules,
            Path::new(".git/modules"),
            1,
            &mut judged,
            &mut left,
        );
        self.judge_worktrees(&self.repository.join(".git"), 1, &mut judged);
        left.append(&mut judged.worktrees);
        left.sort();
        left.dedup();
        let mut header = Header::default();
        for folder in left {
            let bytes = folder.into_vec();
            if header.left_out.len() < MAX_LEFT_OUT && bytes.len() <= MAX_PATH_BYTES {
                header.left_out.push(hex(&bytes));
            } else {
                header.left_out_omitted = header.left_out_omitted.saturating_add(1);
            }
        }
        Ok(header)
    }

    /// Whether the repository of the working folder `folder`, or one inside
    /// it, has a changed or untracked file or a commit of its own. `pointer`
    /// is what its `HEAD` has to be. One that git cannot read, or that lies
    /// beyond a bound, counts as holding work.
    fn holds_work(
        &self,
        folder: &Path,
        pointer: Option<&str>,
        depth: usize,
        judged: &mut Judged,
    ) -> bool {
        if depth > MAX_REPOSITORY_DEPTH || self.out_of_bounds(judged) {
            judged.bounded = true;
            return true;
        }
        let mut judge = || -> io::Result<bool> {
            let own = self.ask_at(folder, &["rev-parse", "--absolute-git-dir"])?;
            let gitdir = PathBuf::from(OsString::from_vec(own));
            judged.seen.insert(gitdir.clone());
            if let Some(pointer) = pointer {
                let head = self.ask_at(folder, &["rev-parse", "--verify", "HEAD"])?;
                if head != pointer.as_bytes() {
                    return Ok(true);
                }
            }
            // Its own commits first: that also learns what the pointers of a
            // given commit name, which the repositories inside are held to.
            let own = self.has_own_commits(&gitdir, judged)?;
            self.judge_worktrees(&gitdir, depth, judged);
            if own || self.has_changes(folder, &gitdir, depth, judged)? {
                return Ok(true);
            }
            let mut kept = Vec::new();
            let modules = gitdir.join(MODULES);
            self.judge_modules(&modules, Path::new(MODULES), depth + 1, judged, &mut kept);
            Ok(!kept.is_empty())
        };
        let holds = judge().unwrap_or(true);
        judged.bounded |= Instant::now() >= self.judge_until;
        holds
    }

    fn out_of_bounds(&self, judged: &Judged) -> bool {
        judged.seen.len() >= MAX_REPOSITORIES || Instant::now() >= self.judge_until
    }

    /// Whether the working folder `folder` of the repository at `gitdir` has a
    /// changed or untracked file, or a repository inside it holds work.
    fn has_changes(
        &self,
        folder: &Path,
        gitdir: &Path,
        depth: usize,
        judged: &mut Judged,
    ) -> io::Result<bool> {
        if !self.status(folder, gitdir)?.is_empty() {
            return Ok(true);
        }
        // An unborn `HEAD` points at nothing.
        let head = ["rev-parse", "--verify", "-q", "HEAD"];
        let links = match self.ask_in(folder, gitdir, &head, None) {
            Ok(_) => {
                let listed = ["ls-tree", "-r", "-z", "HEAD"];
                pointers_in(&self.ask_in(folder, gitdir, &listed, None)?)
            }
            Err(_) => Vec::new(),
        };
        let inside = repositories_below(folder)?;
        for (path, _) in &links {
            if !inside.contains(path) && holds_files(&folder.join(path)) {
                return Ok(true);
            }
        }
        for path in &inside {
            // Git's status has named every other repository that is not
            // ignored.
            if links.iter().any(|(link, _)| link == path)
                && self.holds_work(&folder.join(path), None, depth + 1, judged)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What `git status` says of `folder`, also of the files that a flag in
    /// the index keeps out of it.
    fn status(&self, folder: &Path, gitdir: &Path) -> io::Result<Vec<u8>> {
        let status = [
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ];
        let listed = self.ask_in(folder, gitdir, &["ls-files", "-v", "-z"], None)?;
        let mut assumed = Vec::new();
        let mut skipped = Vec::new();
        for entry in listed.split(|byte| *byte == 0) {
            let [flag, b' ', path @ ..] = entry else {
                continue;
            };
            if flag.is_ascii_lowercase() {
                assumed.extend_from_slice(path);
                assumed.push(0);
            }
            // A sparse checkout has no file at most of the paths it skips,
            // which is no change.
            let there = || fs::symlink_metadata(folder.join(OsStr::from_bytes(path))).is_ok();
            if flag.eq_ignore_ascii_case(&b'S') && there() {
                skipped.extend_from_slice(path);
                skipped.push(0);
            }
        }
        if assumed.is_empty() && skipped.is_empty() {
            return self.ask_in(folder, gitdir, &status, None);
        }
        // The flags are cleared in a copy: the program's index stays as it is.
        let index = PathBuf::from(format!("{}-flags", self.index));
        let original = gitdir.join("index");
        // Git reads a file again when it is as new as the index, so the copy
        // keeps the time of the original.
        let modified = fs::metadata(&original)?.modified()?;
        fs::copy(&original, &index)?;
        File::options()
            .write(true)
            .open(&index)?
            .set_modified(modified)?;
        let asked = (|| {
            for (option, paths) in [
                ("--no-assume-unchanged", assumed),
                ("--no-skip-worktree", skipped),
            ] {
                if !paths.is_empty() {
                    let update = ["update-index", option, "-z", "--stdin"];
                    self.ask_in(folder, gitdir, &update, Some((&index, paths)))?;
                }
            }
            self.ask_in(folder, gitdir, &status, Some((&index, Vec::new())))
        })();
        // Nothing reads it again.
        let _ = fs::remove_file(&index);
        asked
    }

    /// Notes every linked worktree of the repository at `gitdir` that holds
    /// changes and every repository of one's submodules with commits of its
    /// own. A worktree shares the commits and branches of its repository,
    /// which are judged there.
    fn judge_worktrees(&self, gitdir: &Path, depth: usize, judged: &mut Judged) {
        let admins = gitdir.join(WORKTREES);
        let walked = fs::canonicalize(&admins).unwrap_or_else(|_| admins.clone());
        if !judged.walked.insert(walked) {
            return;
        }
        let label = admins.strip_prefix(&self.repository).unwrap_or(&admins);
        let mut left = Vec::new();
        self.walk_worktrees(&admins, label, depth, judged, &mut left);
        judged.worktrees.append(&mut left);
    }

    fn walk_worktrees(
        &self,
        admins: &Path,
        label: &Path,
        depth: usize,
        judged: &mut Judged,
        left: &mut Vec<OsString>,
    ) {
        let entries = match fs::read_dir(admins) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                left.push(label.as_os_str().to_owned());
                return;
            }
        };
        for entry in entries {
            let Ok((admin, kind)) = entry.and_then(|entry| Ok((entry.path(), entry.file_type()?)))
            else {
                left.push(label.as_os_str().to_owned());
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let label = label.join(admin.file_name().unwrap_or_default());
            // Names the folder's `.git` file, absolute or from `admin`.
            let Ok(mut file) = fs::read(admin.join("gitdir")) else {
                left.push(label.clone().into_os_string());
                continue;
            };
            file.truncate(file.trim_ascii_end().len());
            let file = admin.join(OsString::from_vec(file));
            let folder = direct(file.parent().unwrap_or(&file));
            let memory = folder.is_dir() && in_memory(&folder);
            // What lies in memory does not stand for the repositories of its
            // submodules, which lie on the disk: they are named themselves.
            let modules = label.join(MODULES);
            if memory {
                self.judge_modules(&admin.join(MODULES), &modules, depth, judged, left);
            }
            if folder.is_dir() {
                let name = folder.strip_prefix(&self.repository).unwrap_or(&folder);
                let mut name = name.as_os_str().to_owned();
                let beyond = self.out_of_bounds(judged);
                if beyond
                    || self
                        .has_changes(&folder, &admin, depth, judged)
                        .unwrap_or(true)
                {
                    if beyond || Instant::now() >= self.judge_until {
                        name.push(BEYOND_BOUND);
                    }
                    // A running machine still has what lies in its memory.
                    if self.kind == EXPORT_FINAL
                        && memory
                        && self.nothing_staged(&folder, &admin, depth)
                    {
                        name.push(GONE_WITH_MEMORY);
                    }
                    left.push(name);
                }
            } else if !self.nothing_staged_without_folder(&admin, depth) {
                // What was staged stays on the disk after the folder, as of one
                // that went with the memory of an earlier run.
                left.push(label.clone().into_os_string());
            }
            if !memory {
                self.judge_modules(&admin.join(MODULES), &modules, depth, judged, left);
            }
        }
    }

    /// Whether no index of the git directory `gitdir`, whose working folder is
    /// gone, or of a repository below its modules, holds what its `HEAD` does
    /// not. One that git cannot tell of counts as holding some.
    fn nothing_staged_without_folder(&self, gitdir: &Path, depth: usize) -> bool {
        if depth > MAX_REPOSITORY_DEPTH {
            return false;
        }
        let staged = [
            "diff-index",
            "--cached",
            "--name-only",
            "--ignore-submodules=none",
            "HEAD",
        ];
        if gitdir.join("HEAD").is_file()
            && !self
                .ask_git_dir(gitdir, &staged)
                .is_ok_and(|listed| listed.is_empty())
        {
            return false;
        }
        // A name of a submodule can hold slashes.
        let below = if gitdir.join("HEAD").is_file() {
            gitdir.join(MODULES)
        } else {
            gitdir.to_path_buf()
        };
        match fs::read_dir(below) {
            Ok(entries) => entries.into_iter().all(|entry| {
                entry
                    .and_then(|entry| Ok((entry.path(), entry.file_type()?)))
                    .is_ok_and(|(path, kind)| {
                        !kind.is_dir() || self.nothing_staged_without_folder(&path, depth + 1)
                    })
            }),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    }

    /// Whether no index on the disk holds what its `HEAD` does not: that of
    /// the working folder `folder` and of each repository below it. One that
    /// git cannot tell of counts as holding some.
    fn nothing_staged(&self, folder: &Path, gitdir: &Path, depth: usize) -> bool {
        if depth > MAX_REPOSITORY_DEPTH {
            return false;
        }
        let staged = [
            "diff-index",
            "--cached",
            "--name-only",
            "--ignore-submodules=none",
            "HEAD",
        ];
        // An index in memory is gone with the folder.
        let kept = !in_memory(gitdir)
            && !self
                .ask_in(folder, gitdir, &staged, None)
                .is_ok_and(|listed| listed.is_empty());
        let below = || {
            repositories_below(folder).is_ok_and(|inside| {
                inside.iter().all(|path| {
                    let inner = folder.join(path);
                    self.ask_at(&inner, &["rev-parse", "--absolute-git-dir"])
                        .is_ok_and(|gitdir| {
                            let gitdir = PathBuf::from(OsString::from_vec(gitdir));
                            self.nothing_staged(&inner, &gitdir, depth + 1)
                        })
                })
            })
        };
        !kept && below()
    }

    /// Adds to `left` the name, under `label`, of every repository below the
    /// folder `modules` that has commits of its own and was not judged with a
    /// working folder.
    fn judge_modules(
        &self,
        modules: &Path,
        label: &Path,
        depth: usize,
        judged: &mut Judged,
        left: &mut Vec<OsString>,
    ) {
        let beyond = || {
            let mut name = label.as_os_str().to_owned();
            name.push(BEYOND_BOUND);
            name
        };
        let entries = match fs::read_dir(modules) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                left.push(label.as_os_str().to_owned());
                return;
            }
        };
        for entry in entries {
            let Ok((path, kind)) = entry.and_then(|entry| Ok((entry.path(), entry.file_type()?)))
            else {
                left.push(label.as_os_str().to_owned());
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let label = label.join(path.file_name().unwrap_or_default());
            if depth > MAX_REPOSITORY_DEPTH || self.out_of_bounds(judged) {
                judged.bounded = true;
                left.push(beyond());
                return;
            }
            // A name of a submodule can hold slashes, so not every folder is a
            // repository.
            if !path.join("HEAD").is_file() {
                self.judge_modules(&path, &label, depth + 1, judged, left);
                continue;
            }
            let gitdir = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if judged.seen.insert(gitdir.clone())
                && self.has_own_commits(&gitdir, judged).unwrap_or(true)
            {
                left.push(label.clone().into_os_string());
            }
            self.judge_worktrees(&gitdir, depth + 1, judged);
            let inner = label.join(MODULES);
            self.judge_modules(&gitdir.join(MODULES), &inner, depth + 1, judged, left);
        }
    }

    /// Whether the repository at `gitdir` has a commit of its own on `HEAD`, a
    /// branch, the stash or another ref: one that no remote on another computer
    /// holds, that the export does not carry, that is not beyond the boundary
    /// of a shallow clone and is not a pointer the session was given. A tag counts when its commit was made
    /// there, or is dated after the session's first start.
    fn has_own_commits(&self, gitdir: &Path, judged: &mut Judged) -> io::Result<bool> {
        let ask = |arguments: &[&str]| self.ask_git_dir(gitdir, arguments);
        let text = |arguments: &[&str]| -> io::Result<String> {
            Ok(String::from_utf8_lossy(&ask(arguments)?).into_owned())
        };
        let mut given = String::new();
        if !judged.given.is_empty() {
            let mut arguments = vec!["rev-list", "--no-walk", "--ignore-missing"];
            arguments.extend(judged.given.iter().map(String::as_str));
            given = text(&arguments)?;
        }
        // What the pointers of a given commit name was given with it.
        for commit in given.lines() {
            let links = self.pointers_of(gitdir, commit)?;
            judged.given.extend(links.into_iter().map(|(_, hash)| hash));
        }
        let mut wanted = Vec::new();
        if ask(&["rev-parse", "--verify", "-q", "HEAD"]).is_ok() {
            wanted.push("HEAD".to_owned());
        }
        if ask(&["rev-parse", "--verify", "-q", "refs/stash"]).is_ok() {
            // Each older stash is an entry of its reflog alone.
            let stashes = text(&["reflog", "show", "--format=%H", "refs/stash"])?;
            wanted.extend(stashes.lines().map(str::to_owned));
        }
        wanted.extend(self.tags_made_in(gitdir)?);
        let shallow = ask(&["rev-parse", "--git-path", "shallow"])?;
        let shallow = gitdir.join(OsStr::from_bytes(&shallow));
        let boundary = match fs::read_to_string(shallow) {
            Ok(boundary) => boundary,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let mut arguments = vec!["rev-list", "--exclude=refs/tags/*", "--all"];
        arguments.extend(wanted.iter().map(String::as_str));
        arguments.push("--not");
        let remotes = self.remotes_elsewhere(gitdir);
        arguments.extend(remotes.iter().map(String::as_str));
        arguments.extend(given.lines());
        arguments.extend(boundary.lines());
        arguments.push("--");
        let own = text(&arguments)?;
        Ok(!own.is_empty() && !self.carries(own.lines(), &judged.carried))
    }

    /// Whether the history of `head` in the checkout holds every one of
    /// `commits`, as after a clone of the checkout itself.
    fn carries<'a>(&self, commits: impl Iterator<Item = &'a str>, head: &str) -> bool {
        let commits: Vec<&str> = commits.collect();
        if commits.len() > MAX_LOOKED_UP {
            return false;
        }
        let mut arguments = vec!["rev-list", "--count"];
        arguments.extend(commits);
        arguments.extend(["--not", head, &self.base]);
        arguments.extend(self.extra.as_deref());
        arguments.push("--");
        // Git fails on a commit the checkout does not have.
        self.line(&arguments).is_ok_and(|left| left == "0")
    }

    /// The `rev-list` arguments for the tracking refs of the remotes of the
    /// repository at `gitdir` that lie on another computer: what was pushed to
    /// the guest's own disk goes with it.
    fn remotes_elsewhere(&self, gitdir: &Path) -> Vec<String> {
        let pattern = r"^remote\..*\.(url|pushurl)$";
        // Fails where no remote is set.
        let listed = self
            .ask_git_dir(gitdir, &["config", "--get-regexp", pattern])
            .unwrap_or_default();
        let mut remotes: BTreeMap<&str, bool> = BTreeMap::new();
        let listed = String::from_utf8_lossy(&listed);
        for line in listed.lines() {
            let Some((key, address)) = line.split_once(' ') else {
                continue;
            };
            let Some((name, _)) = key
                .strip_prefix("remote.")
                .and_then(|key| key.rsplit_once('.'))
            else {
                continue;
            };
            *remotes.entry(name).or_insert(true) &= is_network_address(address);
        }
        remotes
            .into_iter()
            .filter(|(_, elsewhere)| *elsewhere)
            .map(|(name, _)| format!("--remotes={name}/*"))
            .collect()
    }

    /// The tagged commits of the repository at `gitdir` that were made there,
    /// by its reflogs or their date; every tagged commit when it keeps none.
    fn tags_made_in(&self, gitdir: &Path) -> io::Result<Vec<String>> {
        let text = |arguments: &[&str]| -> io::Result<String> {
            Ok(String::from_utf8_lossy(&self.ask_git_dir(gitdir, arguments)?).into_owned())
        };
        // An annotated tag has no date of its own here, so its fields are
        // apart by a byte that keeps an empty one in its place.
        let format = "--format=%(objecttype)%09%(objectname)%09%(committerdate:unix)\
                      %09%(*objecttype)%09%(*objectname)%09%(*committerdate:unix)";
        // Each tagged commit with its committer date.
        let tags: Vec<(String, u64)> = text(&["for-each-ref", format, "refs/tags"])?
            .lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                let (objects, _) = fields.as_chunks::<3>();
                let found = objects.iter().find(|field| field[0] == "commit")?;
                // One whose date cannot be told counts as new.
                Some((found[1].to_owned(), found[2].parse().unwrap_or(u64::MAX)))
            })
            .collect();
        let every = |tags: Vec<(String, u64)>| tags.into_iter().map(|(tag, _)| tag).collect();
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        // A repository without a `HEAD` commit lists no reflog.
        let reflog = text(&["reflog", "show", "--all", "--format=%H %gs"]).unwrap_or_default();
        if reflog.is_empty() {
            return Ok(every(tags));
        }
        let made: BTreeSet<&str> = reflog
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(_, entry)| !ARRIVALS.iter().any(|arrival| entry.starts_with(arrival)))
            .map(|(commit, _)| commit)
            .collect();
        Ok(tags
            .into_iter()
            .filter(|(tag, date)| *date >= self.started || made.contains(tag.as_str()))
            .map(|(tag, _)| tag)
            .collect())
    }

    /// The commit pointers in the tree of `commit` of the checkout: each path
    /// with its hash.
    fn pointers(&self, commit: &str) -> io::Result<Vec<(OsString, String)>> {
        // The checkout's own, which no bound of judging ends.
        let mut command = self.git();
        command.arg("-C").arg(&self.repository);
        let listed = ask(command, &["ls-tree", "-r", "-z", commit], None)?;
        Ok(pointers_in(&listed))
    }

    fn pointers_of(&self, gitdir: &Path, commit: &str) -> io::Result<Vec<(OsString, String)>> {
        let listed = self.ask_git_dir(gitdir, &["ls-tree", "-r", "-z", commit])?;
        Ok(pointers_in(&listed))
    }

    /// What git prints in the repository of the folder `folder`.
    fn ask_at(&self, folder: &Path, arguments: &[&str]) -> io::Result<Vec<u8>> {
        let mut command = self.git();
        command.arg("-C").arg(folder);
        ask(command, arguments, Some(self.judge_until))
    }

    /// What git prints of the working folder `folder` of the repository at
    /// `gitdir`, with the index and the input of `with`.
    fn ask_in(
        &self,
        folder: &Path,
        gitdir: &Path,
        arguments: &[&str],
        with: Option<(&Path, Vec<u8>)>,
    ) -> io::Result<Vec<u8>> {
        let mut command = self.git();
        command.arg("-C").arg(folder);
        command.arg("--git-dir").arg(gitdir);
        command.arg("--work-tree").arg(folder);
        if let Some((index, input)) = with {
            command.env("GIT_INDEX_FILE", index);
            if !input.is_empty() {
                let list = PathBuf::from(format!("{}-input", self.index));
                fs::write(&list, input)?;
                command.stdin(File::open(&list)?);
                // Git holds it open.
                fs::remove_file(&list)?;
            }
        }
        ask(command, arguments, Some(self.judge_until))
    }

    /// What git prints of the repository at `gitdir`, with or without its
    /// working folder.
    fn ask_git_dir(&self, gitdir: &Path, arguments: &[&str]) -> io::Result<Vec<u8>> {
        let mut command = self.git();
        // Over a `core.worktree` whose folder is gone.
        command.arg("--git-dir").arg(gitdir);
        command.arg("--work-tree").arg(gitdir);
        ask(command, arguments, Some(self.judge_until))
    }

    /// Sends `header` and the pack of what its tip adds to `excluded`.
    fn send(&self, to_host: &mut File, header: &Header, excluded: &[&str]) -> io::Result<()> {
        let mut head = Vec::new();
        header.write(&mut head)?;
        let Some(tip) = &header.tip else {
            return stream::send(&mut head.as_slice(), to_host);
        };
        let mut pack = self
            .git()
            .args(["pack-objects", "--revs", "--stdout", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (Some(mut wanted), Some(packed)) = (pack.stdin.take(), pack.stdout.take()) else {
            return Err(io::Error::other("git was started without its pipes"));
        };
        writeln!(wanted, "{tip}")?;
        for commit in excluded {
            writeln!(wanted, "^{commit}")?;
        }
        drop(wanted);
        // The host answers only once the pack was whole: a git that fails
        // ends the program before the transfer's end is sent.
        let mut whole = head.as_slice().chain(Ended { packed, git: pack });
        stream::send(&mut whole, to_host)
    }

    fn line(&self, arguments: &[&str]) -> io::Result<String> {
        let output = checked(
            self.git()
                .args(arguments)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()?,
        )?;
        Ok(String::from_utf8_lossy(&output).trim().to_owned())
    }

    fn git(&self) -> Command {
        let mut command = Command::new(GIT);
        command
            .args([
                OsStr::new("-C"),
                self.repository.as_os_str(),
                OsStr::new("-c"),
                OsStr::new("safe.directory=*"),
                OsStr::new("-c"),
                OsStr::new("core.hooksPath=/dev/null"),
                OsStr::new("-c"),
                OsStr::new("core.fsmonitor=false"),
            ])
            .env_clear()
            .env("PATH", GUEST_PATH)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_OBJECT_DIRECTORY", OBJECTS)
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                self.repository.join(".git/objects"),
            )
            .env("GIT_AUTHOR_NAME", &self.author_name)
            .env("GIT_AUTHOR_EMAIL", &self.author_email)
            .env("GIT_COMMITTER_NAME", &self.author_name)
            .env("GIT_COMMITTER_EMAIL", &self.author_email)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        command
    }
}

/// Runs a git of the checkout's settings on a repository of its own, and ends
/// it at `until`.
fn ask(mut command: Command, arguments: &[&str], until: Option<Instant>) -> io::Result<Vec<u8>> {
    let child = command
        // Its objects are its own, not those of the clone around it.
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        // The program may still run and want the index.
        .env("GIT_OPTIONAL_LOCKS", "0")
        // A partial clone would ask its remote for each object it lacks.
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = match until {
        None => child.wait_with_output()?,
        Some(until) => waited(child, until)?,
    };
    Ok(checked(output)?.trim_ascii_end().to_vec())
}

/// The output of `child`, which is killed at `until`. What it started itself
/// can hold its pipes open, so the reader is left behind then.
fn waited(child: std::process::Child, until: Instant) -> io::Result<Output> {
    let process = i32::try_from(child.id()).map(Pid::from_raw);
    let (done, waiting) = mpsc::channel();
    thread::spawn(move || {
        // Nobody waits any more for one that was too late.
        let _ = done.send(child.wait_with_output());
    });
    match waiting.recv_timeout(until.saturating_duration_since(Instant::now())) {
        Ok(output) => output,
        Err(_late) => {
            if let Ok(process) = process {
                // Gone already is what this asks for.
                let _ = kill(process, Signal::SIGKILL);
            }
            Err(io::Error::other("git took too long"))
        }
    }
}

/// Whether a remote at `address` lies on another computer: a URL of a network
/// protocol, or the short `host:path` of ssh. A path and a `file` URL lie on
/// this one, and a `name::` address runs a program that can reach anything.
fn is_network_address(address: &str) -> bool {
    if let Some((scheme, _)) = address.split_once("://") {
        return NETWORK_SCHEMES.contains(&scheme);
    }
    !address.contains("::")
        && address
            .split_once(':')
            .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'))
}

/// Whether `folder` lies in the memory of the guest. Its filesystem tells: the
/// checkout can lie below one of these paths and stays on the session disk.
fn in_memory(folder: &Path) -> bool {
    let device = |path: &Path| fs::metadata(path).map(|metadata| metadata.dev());
    let Ok(own) = device(folder) else {
        return false;
    };
    IN_MEMORY
        .iter()
        .any(|memory| device(Path::new(memory)).is_ok_and(|device| device == own))
}

/// `path` with its `.` and `..` components taken away.
fn direct(path: &Path) -> PathBuf {
    let mut direct = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                direct.pop();
            }
            Component::CurDir => {}
            part => direct.push(part),
        }
    }
    direct
}

/// Every folder below `root` that has a `.git` entry, relative to it; none
/// below another of them.
fn repositories_below(root: &Path) -> io::Result<Vec<OsString>> {
    let mut found = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(root.join(&folder))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() || entry.file_name() == ".git" {
                continue;
            }
            let below = folder.join(entry.file_name());
            if root.join(&below).join(".git").symlink_metadata().is_ok() {
                found.push(below.into_os_string());
            } else {
                pending.push(below);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Whether `folder` is a directory with something in it; one that cannot be
/// listed counts.
fn holds_files(folder: &Path) -> bool {
    match fs::symlink_metadata(folder) {
        Ok(metadata) if metadata.is_dir() => {
            fs::read_dir(folder).map_or(true, |mut entries| entries.next().is_some())
        }
        // A file or a link where the pointer is shows as a change of its own.
        _ => false,
    }
}

/// The commit pointers of an `ls-tree -z` listing.
fn pointers_in(listed: &[u8]) -> Vec<(OsString, String)> {
    listed
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let tab = entry.iter().position(|byte| *byte == b'\t')?;
            let mut fields = entry[..tab].split(u8::is_ascii_whitespace);
            if fields.next() != Some(b"160000") {
                return None;
            }
            let hash = String::from_utf8(fields.nth(1)?.to_vec()).ok()?;
            Some((OsString::from_vec(entry[tab + 1..].to_vec()), hash))
        })
        .collect()
}

/// The pack git writes, which ends with an error unless git succeeded.
struct Ended {
    packed: std::process::ChildStdout,
    git: std::process::Child,
}

impl Read for Ended {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.packed.read(buf)?;
        if read == 0 && !self.git.wait()?.success() {
            return Err(io::Error::other("git cannot write the pack"));
        }
        Ok(read)
    }
}

fn failed(error: &io::Error) -> Header {
    let mut reason = error.to_string();
    let mut end = reason.len().min(MAX_REASON_BYTES);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason.truncate(end);
    Header {
        failure: Some(reason),
        ..Header::default()
    }
}

fn succeed(command: &mut Command) -> io::Result<()> {
    checked(command.stderr(Stdio::piped()).output()?).map(|_output| ())
}

/// The standard output of a git that succeeded, else its last words.
fn checked(output: Output) -> io::Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let last = said.trim().lines().last().unwrap_or("it says nothing");
    Err(io::Error::other(format!("git: {last}")))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // A `String` takes every write.
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// The exit of the program that carries out an export, named by `arguments`:
/// repository, base, extra commit or `-`, author name, author address, the
/// session's first start, `final` or `live`, and the number of the request.
pub(crate) fn run(arguments: impl Iterator<Item = OsString>) -> std::process::ExitCode {
    let mut arguments = arguments;
    let mut text = || arguments.next().and_then(|value| value.into_string().ok());
    let (
        Some(repository),
        Some(base),
        Some(extra),
        Some(author_name),
        Some(author_email),
        Some(started),
        Some(kind),
        Some(request),
    ) = (
        text(),
        text(),
        text(),
        text(),
        text(),
        text(),
        text(),
        text(),
    )
    else {
        return std::process::ExitCode::FAILURE;
    };
    let (Ok(request), Ok(started)) = (request.parse(), started.parse()) else {
        return std::process::ExitCode::FAILURE;
    };
    let work = Work {
        request,
        repository: Path::new(&repository).to_path_buf(),
        base,
        extra: (extra != "-").then_some(extra),
        author_name,
        author_email,
        started,
        judge_until: Instant::now() + JUDGING,
        index: format!("{INDEX_PREFIX}{}", std::process::id()),
        kind: if kind == "final" {
            EXPORT_FINAL
        } else {
            EXPORT_LIVE
        },
    };
    let exported = work.export();
    // Nothing reads it again.
    let _ = fs::remove_file(&work.index);
    match exported {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // The machine's console is all there is to tell.
            let _ = writeln!(io::stderr(), "export: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
