//! What leaves the guest when its program ended: the new commits first, then a
//! snapshot of the working tree, so that a snapshot that cannot be made never
//! holds back commits.
//!
//! It is a program of its own, which the first process runs and ends at its
//! deadline. The repository is the guest's: nothing here protects against it,
//! the host's import does.

// Rust guideline compliant 2026-12-23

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
/// Times a snapshot is tried: a repository can appear while it is made.
const SNAPSHOT_TRIES: usize = 2;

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
                    let mut header = self.named(head, nested)?;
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
        let mut found = Vec::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(self.repository.join(&folder))? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() || entry.file_name() == ".git" {
                    continue;
                }
                let below = folder.join(entry.file_name());
                if self
                    .repository
                    .join(&below)
                    .join(".git")
                    .symlink_metadata()
                    .is_ok()
                {
                    found.push(below.into_os_string());
                } else {
                    pending.push(below);
                }
            }
        }
        found.sort();
        Ok(found)
    }

    /// A header that names the folders of `nested` the owner would miss: not
    /// those that are ignored anyway, nor submodules that hold nothing beside
    /// what `head` points at.
    fn named(&self, head: &str, nested: Vec<OsString>) -> io::Result<Header> {
        let mut header = Header::default();
        for folder in nested {
            let ignored = self
                .git()
                .args(["check-ignore", "--quiet", "--"])
                .arg(&folder)
                .status()?
                .success();
            let entry = checked(
                self.git()
                    .args(["ls-tree", head, "--"])
                    .arg(&folder)
                    .stderr(Stdio::piped())
                    .output()?,
            )?;
            if ignored || self.only_points(&folder, &entry) {
                continue;
            }
            let bytes = folder.into_vec();
            if header.left_out.len() < MAX_LEFT_OUT && bytes.len() <= MAX_PATH_BYTES {
                header.left_out.push(hex(&bytes));
            } else {
                header.left_out_omitted = header.left_out_omitted.saturating_add(1);
            }
        }
        Ok(header)
    }

    /// Whether `entry` is a commit pointer and the repository at `folder` has
    /// it checked out, has no change in its working tree and has no commit of
    /// its own on `HEAD`, a local branch or the stash. A commit of its own is
    /// one that none of its remotes holds, that is not beyond the boundary of
    /// a shallow clone and is not the pointer the session was given. One that
    /// git cannot read is not.
    fn only_points(&self, folder: &OsStr, entry: &[u8]) -> bool {
        let mut fields = entry.split(u8::is_ascii_whitespace);
        if fields.next() != Some(b"160000") {
            return false;
        }
        let Some(pointer) = fields.nth(1) else {
            return false;
        };
        let ask = |arguments: &[&str]| -> io::Result<Vec<u8>> {
            let output = self
                .git()
                // Its objects are its own, not those of the clone around it.
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
                // The program may still run and want the index.
                .env("GIT_OPTIONAL_LOCKS", "0")
                .arg("-C")
                .arg(folder)
                .args(arguments)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()?;
            Ok(checked(output)?.trim_ascii_end().to_vec())
        };
        // A pointer the session moved may name a commit that only this clone
        // has.
        let given = || -> io::Result<bool> {
            let output = self
                .git()
                .args(["ls-tree", &self.base, "--"])
                .arg(folder)
                .stderr(Stdio::piped())
                .output()?;
            Ok(checked(output)? == entry)
        };
        let own = || -> io::Result<bool> {
            let mut arguments = vec!["rev-list", "--count", "HEAD", "--branches"];
            let stash = ask(&["for-each-ref", "--format=%(objectname)", "refs/stash"])?;
            arguments.extend((!stash.is_empty()).then_some("refs/stash"));
            arguments.extend(["--not", "--remotes"]);
            if given()? {
                arguments.extend(std::str::from_utf8(pointer).ok());
            }
            let shallow = ask(&["rev-parse", "--git-path", "shallow"])?;
            let shallow = self
                .repository
                .join(folder)
                .join(OsStr::from_bytes(&shallow));
            let boundary = match fs::read_to_string(shallow) {
                Ok(boundary) => boundary,
                Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(error),
            };
            arguments.extend(boundary.lines());
            Ok(ask(&arguments)? != b"0")
        };
        ask(&["rev-parse", "--verify", "HEAD"]).is_ok_and(|head| head == pointer)
            && ask(&["status", "--porcelain", "--untracked-files=all"])
                .is_ok_and(|changes| changes.is_empty())
            && own().is_ok_and(|own| !own)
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
