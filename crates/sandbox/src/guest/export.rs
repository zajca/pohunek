//! What leaves the guest when its program ended: the new commits first, then a
//! snapshot of the working tree, so that a snapshot that cannot be made never
//! holds back commits.
//!
//! It is a program of its own, which the first process runs and ends at its
//! deadline. The repository is the guest's: nothing here protects against it,
//! the host's import does.

// Rust guideline compliant 2026-12-23

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use pohunek_sandbox::import::{stream, Header, EXPORT_FINAL, EXPORT_LIVE};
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
/// Deepest one of them may lie inside others.
const MAX_REPOSITORY_DEPTH: usize = 16;
/// What the name of a folder gets when a bound above kept it from being judged.
const BEYOND_BOUND: &str = " (not looked at: too many repositories, or too deep)";
/// Where a clone keeps the repositories of its submodules.
const MODULES: &str = "modules";
/// Starts of a reflog entry under which a commit arrived from elsewhere or was
/// only checked out.
const ARRIVALS: [&str; 3] = ["checkout:", "clone:", "fetch"];
/// Times a snapshot is tried: a repository can appear while it is made.
const SNAPSHOT_TRIES: usize = 2;

/// What one export has seen of the repositories below the checkout.
#[derive(Default)]
struct Judged {
    /// The commit pointers the session was given.
    given: BTreeSet<String>,
    /// The git directories looked at.
    seen: BTreeSet<PathBuf>,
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
        Ok(self.line(&arguments)? != "0")
    }

    /// A commit of the working tree on `head`, when it differs: tracked files
    /// and untracked ones that are not ignored, without any folder that holds
    /// a repository of its own.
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
        let mut paths = b".\0".to_vec();
        for folder in nested {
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
        let tree = checked(
            self.git()
                .env("GIT_INDEX_FILE", &self.index)
                .arg("write-tree")
                .stderr(Stdio::piped())
                .output()?,
        )?;
        Ok(String::from_utf8_lossy(&tree).trim().to_owned())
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
        let mut judged = Judged::default();
        for commit in std::iter::once(&self.base).chain(self.extra.as_ref()) {
            let links = self.pointers(None, commit)?;
            judged.given.extend(links.into_iter().map(|(_, hash)| hash));
        }
        let links = self.pointers(None, head)?;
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
        left.sort();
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
        if depth > MAX_REPOSITORY_DEPTH || judged.seen.len() >= MAX_REPOSITORIES {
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
            let changes = self.ask_at(
                folder,
                &[
                    "status",
                    "--porcelain",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ],
            )?;
            if !changes.is_empty() || self.has_own_commits(&gitdir, judged)? {
                return Ok(true);
            }
            // An unborn `HEAD` points at nothing.
            let links = match self.ask_at(folder, &["rev-parse", "--verify", "-q", "HEAD"]) {
                Ok(_) => self.pointers(Some(folder), "HEAD")?,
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
            let mut kept = Vec::new();
            let modules = gitdir.join(MODULES);
            self.judge_modules(&modules, Path::new(MODULES), depth + 1, judged, &mut kept);
            Ok(!kept.is_empty())
        };
        judge().unwrap_or(true)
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
            if depth > MAX_REPOSITORY_DEPTH || judged.seen.len() >= MAX_REPOSITORIES {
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
            let inner = label.join(MODULES);
            self.judge_modules(&gitdir.join(MODULES), &inner, depth + 1, judged, left);
        }
    }

    /// Whether the repository at `gitdir` has a commit of its own on `HEAD`, a
    /// branch, the stash or another ref: one that none of its remotes holds,
    /// that is not beyond the boundary of a shallow clone and is not a pointer
    /// the session was given. A tag counts when its commit was made there.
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
        let mut arguments = vec!["rev-list", "--count", "--exclude=refs/tags/*", "--all"];
        arguments.extend(wanted.iter().map(String::as_str));
        arguments.extend(["--not", "--remotes"]);
        arguments.extend(given.lines());
        arguments.extend(boundary.lines());
        Ok(ask(&arguments)? != b"0")
    }

    /// The tagged commits of the repository at `gitdir` that were made there,
    /// by its reflogs; every tagged commit when it keeps none.
    fn tags_made_in(&self, gitdir: &Path) -> io::Result<Vec<String>> {
        let text = |arguments: &[&str]| -> io::Result<String> {
            Ok(String::from_utf8_lossy(&self.ask_git_dir(gitdir, arguments)?).into_owned())
        };
        let format = "--format=%(objecttype) %(objectname) %(*objecttype) %(*objectname)";
        let tags: Vec<String> = text(&["for-each-ref", format, "refs/tags"])?
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                while let (Some(kind), Some(object)) = (words.next(), words.next()) {
                    if kind == "commit" {
                        return Some(object.to_owned());
                    }
                }
                None
            })
            .collect();
        if tags.is_empty() {
            return Ok(tags);
        }
        // A repository without a `HEAD` commit lists no reflog.
        let reflog = text(&["reflog", "show", "--all", "--format=%H %gs"]).unwrap_or_default();
        if reflog.is_empty() {
            return Ok(tags);
        }
        let made: BTreeSet<&str> = reflog
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(_, entry)| !ARRIVALS.iter().any(|arrival| entry.starts_with(arrival)))
            .map(|(commit, _)| commit)
            .collect();
        Ok(tags
            .into_iter()
            .filter(|tag| made.contains(tag.as_str()))
            .collect())
    }

    /// The commit pointers in the tree of `commit`, of the repository of
    /// `folder` or of the checkout: each path with its hash.
    fn pointers(&self, folder: Option<&Path>, commit: &str) -> io::Result<Vec<(OsString, String)>> {
        let arguments = ["ls-tree", "-r", "-z", commit];
        let listed = self.ask_at(folder.unwrap_or(&self.repository), &arguments)?;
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
        ask(command, arguments)
    }

    /// What git prints of the repository at `gitdir`, with or without its
    /// working folder.
    fn ask_git_dir(&self, gitdir: &Path, arguments: &[&str]) -> io::Result<Vec<u8>> {
        let mut command = self.git();
        // Over a `core.worktree` whose folder is gone.
        command.arg("--git-dir").arg(gitdir);
        command.arg("--work-tree").arg(gitdir);
        ask(command, arguments)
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

/// Runs a git of the checkout's settings on a repository of its own.
fn ask(mut command: Command, arguments: &[&str]) -> io::Result<Vec<u8>> {
    let output = command
        // Its objects are its own, not those of the clone around it.
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        // The program may still run and want the index.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    Ok(checked(output)?.trim_ascii_end().to_vec())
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
/// repository, base, extra commit or `-`, author name, author address, and
/// `final` or `live`, and the number of the request.
pub(crate) fn run(arguments: impl Iterator<Item = OsString>) -> std::process::ExitCode {
    let mut arguments = arguments;
    let mut text = || arguments.next().and_then(|value| value.into_string().ok());
    let (
        Some(repository),
        Some(base),
        Some(extra),
        Some(author_name),
        Some(author_email),
        Some(kind),
        Some(request),
    ) = (text(), text(), text(), text(), text(), text(), text())
    else {
        return std::process::ExitCode::FAILURE;
    };
    let Ok(request) = request.parse() else {
        return std::process::ExitCode::FAILURE;
    };
    let work = Work {
        request,
        repository: Path::new(&repository).to_path_buf(),
        base,
        extra: (extra != "-").then_some(extra),
        author_name,
        author_email,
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
