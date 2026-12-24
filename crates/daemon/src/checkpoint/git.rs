//! Git runs of a session move.
//!
//! Every command is built by [`git_command`] with the checkout's hook layer
//! skipped, so no hook, fsmonitor, filter driver or configured hook runs.
//! Input and output go through files in a scratch directory, which lets a
//! command move any amount of data without pipe limits.

// Rust guideline compliant 2026-12-22

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{ContentError, Context};
use crate::worktree::{
    git_command, output_failure_message, redact_url_credentials, run_output_bounded, GitScope,
    RepoHookLayer,
};

/// Largest listing read into memory: the paths of a very large repository.
const MAX_LISTING_BYTES: u64 = 256 * 1024 * 1024;
/// Longest error text kept from git.
const MAX_ERROR_BYTES: u64 = 4 * 1024;
/// First and longest pause between two looks at a running git.
const POLL_START: Duration = Duration::from_millis(1);
const POLL_LIMIT: Duration = Duration::from_millis(20);

/// The configuration keys that give a filter driver its storing program.
const FILTER_DRIVER_KEYS: &str = r"^filter\..*\.(clean|process)$";

/// Settings of a run whose writes have to be on disk once git returns.
const DURABLE_SETTINGS: &[&str] = &["core.fsync=all", "core.fsyncMethod=fsync"];

/// Settings of every run: no background maintenance, no line-ending
/// conversion, strict path and object checks, no transport except a local
/// file, and a harmless stand-in for the program a repository may name to
/// list the refs of an alternate object store.
const SETTINGS: &[&str] = &[
    "gc.auto=0",
    "submodule.recurse=false",
    "maintenance.auto=false",
    "core.autocrlf=false",
    "core.safecrlf=false",
    "core.protectHFS=true",
    "core.protectNTFS=true",
    "protocol.allow=never",
    "protocol.file.allow=always",
    "core.quotePath=false",
    "core.alternateRefsCommand=true",
    "fetch.fsckObjects=true",
    "transfer.fsckObjects=true",
    // Git only warns about these names by default.
    "fetch.fsck.fullPathname=error",
    "fetch.fsck.hasDot=error",
    "fetch.fsck.hasDotdot=error",
    "fetch.fsck.hasDotgit=error",
];

/// Variables of every run: no lazy fetch of a partial clone (it would start a
/// transport), no replacement objects and no index refresh as a side effect.
const ENVIRONMENT: [(&str, &str); 4] = [
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

/// The fixed identity of the two move commits; with a fixed date the content
/// and the message alone decide the commit id.
const COMMIT_IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "pohunek"),
    ("GIT_AUTHOR_EMAIL", "pohunek@localhost"),
    ("GIT_AUTHOR_DATE", "@0 +0000"),
    ("GIT_COMMITTER_NAME", "pohunek"),
    ("GIT_COMMITTER_EMAIL", "pohunek@localhost"),
    ("GIT_COMMITTER_DATE", "@0 +0000"),
];

/// One repository or worktree git runs against.
#[derive(Debug, Clone)]
pub(super) struct Git<'a> {
    context: &'a Context,
    repo: PathBuf,
    scratch: &'a Path,
    index: Option<PathBuf>,
    /// Where new objects go instead of the repository, and the repository's
    /// own objects, which are then only read.
    objects: Option<(PathBuf, PathBuf)>,
    /// Whether git flushes what it writes.
    durable: bool,
}

/// The exit status of a run and the file holding its standard output.
struct Finished {
    status: ExitStatus,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl<'a> Git<'a> {
    pub(super) fn new(context: &'a Context, repo: &Path, scratch: &'a Path) -> Self {
        Self {
            context,
            repo: repo.to_path_buf(),
            scratch,
            index: None,
            objects: None,
            durable: false,
        }
    }

    /// This repository with git flushing what it writes.
    pub(super) fn durable(self) -> Self {
        Self {
            durable: true,
            ..self
        }
    }

    /// The same runs against the checkout `repo`, with its own index.
    pub(super) fn at(&self, repo: &Path) -> Self {
        Self {
            repo: repo.to_path_buf(),
            index: None,
            ..self.clone()
        }
    }

    /// This repository with every new object written into the scratch
    /// directory, so that the person's repository does not change.
    pub(super) fn without_writes(self) -> Result<Self, ContentError> {
        let real = PathBuf::from(self.line(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ])?);
        let scratch = self.scratch_file();
        std::fs::create_dir(&scratch).map_err(ContentError::io("create a scratch directory"))?;
        Ok(Self {
            objects: Some((scratch, real)),
            ..self
        })
    }

    /// The filter drivers the repository's configuration gives a program that
    /// stores content, by name. Reading the configuration runs nothing; the
    /// other runs of this module turn the programs off, so they cannot tell.
    pub(super) fn filter_drivers(&self) -> Result<BTreeSet<String>, ContentError> {
        let fail = |message: String| ContentError::Git {
            command: "config".to_owned(),
            message,
        };
        let mut command = crate::git::command(&self.context.search_path).map_err(fail)?;
        command.arg("-C").arg(&self.repo).args([
            "config",
            "--null",
            "--get-regexp",
            FILTER_DRIVER_KEYS,
        ]);
        let output = run_output_bounded(command, self.context.limits.git_timeout).map_err(fail)?;
        // Exit 1 says that no key matches.
        if !output.status.success() && output.status.code() != Some(1) {
            return Err(fail(output_failure_message(&output)));
        }
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|record| {
                let text = std::str::from_utf8(record).ok()?;
                let (key, value) = text.split_once('\n')?;
                let name = key.strip_prefix("filter.")?;
                let (name, _) = name.rsplit_once('.')?;
                (!value.is_empty()).then(|| name.to_owned())
            })
            .collect())
    }

    /// Whether new objects reach the repository.
    pub(super) fn keeps_objects(&self) -> bool {
        self.objects.is_none()
    }

    /// This repository with every command reading and writing `index`.
    pub(super) fn with_index(&self, index: PathBuf) -> Self {
        Self {
            index: Some(index),
            ..self.clone()
        }
    }

    pub(super) fn context(&self) -> &'a Context {
        self.context
    }

    pub(super) fn scope(&self) -> GitScope {
        GitScope::new(RepoHookLayer::Skip, &self.context.search_path)
    }

    pub(super) fn repo(&self) -> &Path {
        &self.repo
    }

    pub(super) fn scratch(&self) -> &Path {
        self.scratch
    }

    /// A new file name in the scratch directory.
    pub(super) fn scratch_file(&self) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        self.scratch
            .join(format!("git-{}", NEXT.fetch_add(1, Ordering::Relaxed)))
    }

    /// Writes `bytes` to a scratch file, for use as standard input.
    pub(super) fn input(&self, bytes: &[u8]) -> Result<PathBuf, ContentError> {
        let path = self.scratch_file();
        std::fs::write(&path, bytes).map_err(ContentError::io("write git input"))?;
        Ok(path)
    }

    /// Runs git and returns its standard output.
    pub(super) fn run(&self, args: &[&str]) -> Result<Vec<u8>, ContentError> {
        self.run_with(args, None)
    }

    /// [`Self::run`] with `input` on standard input.
    pub(super) fn run_with(
        &self,
        args: &[&str],
        input: Option<&Path>,
    ) -> Result<Vec<u8>, ContentError> {
        let finished = self.spawn(args, input)?;
        if !finished.status.success() {
            return Err(failure(args, &finished));
        }
        read_bounded(&finished.stdout, MAX_LISTING_BYTES)
    }

    /// Runs git and returns the file holding its standard output.
    pub(super) fn run_to_file(
        &self,
        args: &[&str],
        input: Option<&Path>,
    ) -> Result<PathBuf, ContentError> {
        let finished = self.spawn(args, input)?;
        if !finished.status.success() {
            return Err(failure(args, &finished));
        }
        Ok(finished.stdout)
    }

    /// Standard output as one trimmed line.
    pub(super) fn line(&self, args: &[&str]) -> Result<String, ContentError> {
        Ok(String::from_utf8_lossy(&self.run(args)?).trim().to_owned())
    }

    /// Like [`Self::line`] for a probe whose exit code 1 means "no".
    pub(super) fn probe(&self, args: &[&str]) -> Result<Option<String>, ContentError> {
        let finished = self.spawn(args, None)?;
        match finished.status.code() {
            Some(0) => {
                let bytes = read_bounded(&finished.stdout, MAX_LISTING_BYTES)?;
                Ok(Some(String::from_utf8_lossy(&bytes).trim().to_owned()))
            }
            Some(1) => Ok(None),
            _ => Err(failure(args, &finished)),
        }
    }

    fn spawn(&self, args: &[&str], input: Option<&Path>) -> Result<Finished, ContentError> {
        let subcommand = args.first().copied().unwrap_or_default();
        let fail = |message: String| ContentError::Git {
            command: subcommand.to_owned(),
            message,
        };
        let mut command = git_command(&self.repo, &self.scope()).map_err(fail)?;
        for setting in SETTINGS {
            command.arg("-c").arg(setting);
        }
        if self.durable {
            for setting in DURABLE_SETTINGS {
                command.arg("-c").arg(setting);
            }
        }
        command.args(args);
        command.envs(ENVIRONMENT).envs(COMMIT_IDENTITY);
        if let Some(index) = &self.index {
            command.env("GIT_INDEX_FILE", index);
        }
        if let Some((written, read)) = &self.objects {
            command.env("GIT_OBJECT_DIRECTORY", written);
            command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", quoted_alternate(read));
        }
        let stdout = self.scratch_file();
        let stderr = self.scratch_file();
        let create =
            |path: &Path| File::create(path).map_err(ContentError::io("create git output"));
        command.stdout(create(&stdout)?).stderr(create(&stderr)?);
        match input {
            Some(path) => {
                command.stdin(File::open(path).map_err(ContentError::io("open git input"))?);
            }
            None => {
                command.stdin(Stdio::null());
            }
        }
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| fail(format!("failed to run git: {error}")))?;
        let timeout = self.context.limits.git_timeout;
        let deadline = Instant::now() + timeout;
        let mut pause = POLL_START;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Ok(Finished {
                        status,
                        stdout,
                        stderr,
                    })
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(POLL_LIMIT);
                }
                other => {
                    // The child is not reaped, so its group id is still its own.
                    if let Some(group) = rustix::process::Pid::from_raw(
                        i32::try_from(child.id()).unwrap_or_default(),
                    ) {
                        if let Err(error) = rustix::process::kill_process_group(
                            group,
                            rustix::process::Signal::KILL,
                        ) {
                            tracing::warn!(%error, "killing a git process group failed");
                        }
                    }
                    if let Err(error) = child.wait() {
                        tracing::warn!(%error, "reaping git failed");
                    }
                    return Err(fail(match other {
                        Err(error) => format!("waiting for git failed: {error}"),
                        Ok(_) => format!("timed out after {timeout:?}"),
                    }));
                }
            }
        }
    }
}

/// `path` as one entry of `GIT_ALTERNATE_OBJECT_DIRECTORIES`, whose entries a
/// colon separates unless git reads them as C-quoted.
fn quoted_alternate(path: &Path) -> std::ffi::OsString {
    let bytes = path.as_os_str().as_bytes();
    if !bytes.iter().any(|byte| matches!(byte, b':' | b'"')) {
        return path.as_os_str().to_owned();
    }
    let mut quoted = vec![b'"'];
    for &byte in bytes {
        if matches!(byte, b'"' | b'\\') {
            quoted.push(b'\\');
        }
        quoted.push(byte);
    }
    quoted.push(b'"');
    std::ffi::OsString::from_vec(quoted)
}

fn failure(args: &[&str], finished: &Finished) -> ContentError {
    let mut message = Vec::new();
    let read = File::open(&finished.stderr)
        .and_then(|file| file.take(MAX_ERROR_BYTES).read_to_end(&mut message));
    let message = match read {
        Ok(_) => redact_url_credentials(String::from_utf8_lossy(&message).trim()),
        Err(error) => format!("its error output is unreadable: {error}"),
    };
    ContentError::Git {
        command: args.first().copied().unwrap_or_default().to_owned(),
        message: format!("{message} ({})", finished.status),
    }
}

/// Reads `path`, refusing a file above `limit` bytes.
pub(super) fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, ContentError> {
    let file = File::open(path).map_err(ContentError::io("open a file"))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(ContentError::io("read a file"))?;
    if bytes.len() as u64 > limit {
        return Err(ContentError::refused(
            "limit_exceeded",
            "a listing is above the supported size",
        ));
    }
    Ok(bytes)
}
