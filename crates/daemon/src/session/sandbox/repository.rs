//! Reading a session's result repository: every git that touches it runs with
//! limits and without attributes, and what it lists is read as it comes.
//!
//! The guest wrote the trees, so how long a list gets is its choice.

// Rust guideline compliant 2026-12-23

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read as _};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use protocol::ProtocolError;

use super::super::diff::session_diff_failed;
use crate::sandbox_host::limit_result_git;
use crate::worktree::{
    run_output_bounded, run_output_bounded_with_input, scoped_git_command, GitScope,
    GIT_COMMAND_TIMEOUT,
};

/// Longest a git that lists or compares whole trees may take.
const LIST_TIMEOUT: Duration = Duration::from_mins(2);
/// Bytes of a failed git's message that are kept.
const MESSAGE_BYTES: u64 = 4096;
/// Most symlinks whose targets are read, among the changed ones and among
/// those that tools follow; further ones count as leading anywhere.
const MAX_LINKS_READ: usize = 256;
/// Most bytes of file names a list of a result repository is kept of. A guest
/// can make long names at any number of paths.
const MAX_LISTED_BYTES: usize = 64 * 1024 * 1024;
/// Most links followed one after another, as file systems bound them.
const MAX_LINK_HOPS: usize = 40;
/// Longest target a link can be made with on Linux (`PATH_MAX` with its NUL),
/// and longest path a link is followed to. A tree can hold longer ones, which
/// count as not followed and keep the walk's cost linear.
const MAX_TARGET_BYTES: usize = 4095;

const COMMIT_POINTER_MODE: &str = "160000";
const SYMLINK_MODE: &str = "120000";

/// Directories and files that a tool reads or runs by itself, matched against
/// every component of a path whatever its case, as some systems ignore it.
const AUTO_RUN_NAMES: &[&str] = &[
    // Pohunek and agents: settings, hooks and instructions.
    ".pohunek",
    ".agents",
    ".claude",
    ".codex",
    ".pi",
    ".opencode",
    ".gemini",
    ".cursor",
    ".windsurf",
    ".muse",
    ".cline",
    ".mcp.json",
    ".cursorrules",
    ".windsurfrules",
    ".clinerules",
    ".aider.conf.yml",
    "agents.md",
    "agents.override.md",
    "claude.md",
    "claude.local.md",
    "gemini.md",
    "opencode.json",
    "opencode.jsonc",
    // Shell and editors.
    ".envrc",
    ".vscode",
    ".idea",
    ".zed",
    ".devcontainer",
    ".devcontainer.json",
    // Hook managers.
    ".husky",
    ".githooks",
    ".pre-commit-config.yaml",
    ".pre-commit-config.yml",
    "lefthook.yml",
    "lefthook.yaml",
    "lefthook.toml",
    "lefthook-local.yml",
    ".lefthook.yml",
    ".lefthook.yaml",
    ".lefthook.toml",
    "lefthook-local.yaml",
    // CI.
    ".github",
    ".gitlab",
    ".gitea",
    ".forgejo",
    ".travis.yml",
    ".gitlab-ci.yml",
    ".circleci",
    ".woodpecker",
    ".woodpecker.yml",
    ".woodpecker.yaml",
    ".drone.yml",
    ".drone.yaml",
    ".buildkite",
    "jenkinsfile",
    "azure-pipelines.yml",
    "azure-pipelines.yaml",
    "bitbucket-pipelines.yml",
    // What git itself acts on.
    ".gitattributes",
    ".gitmodules",
];

/// A git on the owner's repository, which can be a bare one: it is then named
/// as one, which `safe.bareRepository=explicit` requires.
pub(super) fn owner_command(repository: &Path, scope: &GitScope) -> Result<Command, String> {
    let bare = !repository.join(".git").exists() && repository.join("HEAD").is_file();
    scoped_git_command(repository, scope, bare.then_some("."))
}

/// Runs [`owner_command`] with `args`.
pub(super) fn owner_output(
    repository: &Path,
    scope: &GitScope,
    args: &[&str],
) -> Result<Output, ProtocolError> {
    let failed =
        |message: String| session_diff_failed(&format!("git {}: {message}", args.join(" ")));
    let mut command = owner_command(repository, scope).map_err(failed)?;
    command.args(args);
    run_output_bounded(command, GIT_COMMAND_TIMEOUT).map_err(failed)
}

/// Runs [`owner_command`] with `args`, feeding `input` to its stdin.
pub(super) fn owner_input(
    repository: &Path,
    scope: &GitScope,
    args: &[&str],
    input: &[u8],
) -> Result<Output, ProtocolError> {
    let failed =
        |message: String| session_diff_failed(&format!("git {}: {message}", args.join(" ")));
    let mut command = owner_command(repository, scope).map_err(failed)?;
    command.args(args);
    run_output_bounded_with_input(command, GIT_COMMAND_TIMEOUT, input).map_err(failed)
}

/// Said where [`AutoRun::incomplete`] is.
pub(super) const UNFOLLOWED_NOTE: &str =
    "not every link was followed, so every changed file counts as one that tools may run";

/// Said where [`AutoRun::outside`] is not empty.
pub(super) const OUTSIDE_NOTE: &str = "a link leads out of the repository or cannot be followed: \
     what lies behind it was not examined";

/// What of a list of changes something runs or follows by itself.
#[derive(Debug)]
pub(super) struct AutoRun {
    pub(super) paths: Vec<Vec<u8>>,
    /// The bound on links was reached: every change is in `paths`.
    pub(super) incomplete: bool,
    /// Changed links that tools follow to what was not examined. What lies
    /// behind them can differ at any take, so a branch that holds one already
    /// does not settle it.
    pub(super) outside: HashSet<Vec<u8>>,
}

/// One file that differs between two trees.
#[derive(Debug)]
pub(super) struct Change {
    old_mode: String,
    new_mode: String,
    new_id: String,
    pub(super) path: Vec<u8>,
}

/// The result repository of one session.
#[derive(Debug, Clone)]
pub(super) struct ResultRepository {
    /// The git to run.
    pub(super) git: PathBuf,
    /// The bare repository.
    pub(super) directory: PathBuf,
}

impl ResultRepository {
    /// A git on the repository, without its subcommand.
    fn command(&self) -> Command {
        let mut command = crate::git::command_of(&self.git);
        limit_result_git(&mut command);
        command
            .arg("--git-dir")
            .arg(&self.directory)
            .args(["-c", "core.attributesFile=/dev/null"])
            .env("GIT_ATTR_NOSYSTEM", "1");
        command
    }

    /// Runs git for a short answer.
    pub(super) fn run(&self, args: &[&str]) -> Result<Output, String> {
        let mut command = self.command();
        command.args(args);
        run_output_bounded(command, GIT_COMMAND_TIMEOUT)
    }

    /// Runs git and hands its output to `consume` as it comes. An answer that
    /// is cut or missing says nothing about what it would hold, so git has to
    /// succeed.
    pub(super) fn stream<T>(
        &self,
        args: &[&str],
        consume: impl FnOnce(&mut dyn BufRead) -> io::Result<T>,
    ) -> Result<T, String> {
        let mut command = self.command();
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        let (Some(output), Some(mut errors)) = (child.stdout.take(), child.stderr.take()) else {
            return Err("git was started without its pipes".to_owned());
        };
        let (done, finished) = mpsc::channel::<()>();
        thread::scope(|scope| {
            let message = scope.spawn(move || {
                let mut text = Vec::new();
                let read = errors.by_ref().take(MESSAGE_BYTES).read_to_end(&mut text);
                // The rest is drained so that git is not stopped by it.
                let drained = io::copy(&mut errors, &mut io::sink());
                read.and(drained).map(|_bytes| text)
            });
            let watched = scope.spawn(move || {
                let late =
                    finished.recv_timeout(LIST_TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout);
                if late {
                    child.kill()?;
                }
                child.wait().map(|status| (status, late))
            });
            let mut output = BufReader::new(output);
            let consumed = consume(&mut output);
            if consumed.is_ok() {
                // Whatever is left unread must not stop git.
                let _ = io::copy(&mut output, &mut io::sink());
            }
            drop(output);
            drop(done);
            let (status, late) = watched
                .join()
                .map_err(|_panic| "git could not be awaited".to_owned())?
                .map_err(|error| error.to_string())?;
            let message = message
                .join()
                .map_err(|_panic| "git's message could not be read".to_owned())?
                .map_err(|error| error.to_string())?;
            if late {
                return Err("git took too long".to_owned());
            }
            let value = consumed.map_err(|error| error.to_string())?;
            if !status.success() {
                return Err(String::from_utf8_lossy(&message)
                    .trim()
                    .escape_debug()
                    .to_string());
            }
            Ok(value)
        })
    }

    /// The files that differ between two trees. A rename is a removal and an
    /// addition, so a file moved somewhere is seen where it lands.
    pub(super) fn changes(&self, from: &str, to: &str) -> Result<Vec<Change>, String> {
        let args = [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-commit-id",
            "--full-index",
            "--end-of-options",
            from,
            to,
            "--",
        ];
        self.stream(&args, |output| {
            let mut changes = Vec::new();
            let mut listed = 0;
            // `:old new oid oid status`, NUL, path, NUL.
            while let Some(header) = field(output)? {
                let path = field(output)?.ok_or_else(unreadable)?;
                listed = bounded(listed, &path)?;
                changes.push(parse_change(&header, path).ok_or_else(unreadable)?);
            }
            Ok(changes)
        })
    }

    /// The paths of `changes`, which lead to the tree `to`, that something runs
    /// or follows by itself.
    pub(super) fn auto_run(&self, changes: &[Change], to: &str) -> Result<AutoRun, String> {
        let followed = self.followed(to)?;
        let mut flagged = Vec::new();
        let mut outside = HashSet::new();
        let mut links_read = 0;
        for change in changes {
            let listed = is_listed(&change.path);
            let pointer =
                change.old_mode == COMMIT_POINTER_MODE || change.new_mode == COMMIT_POINTER_MODE;
            let link = change.new_mode == SYMLINK_MODE;
            let leaves = !listed && !pointer && link && {
                links_read += 1;
                links_read > MAX_LINKS_READ
                    || leaves_tree(&change.path, &self.target(&change.new_id)?)
            };
            // Past the bound on links, which one leads where is not known. Of
            // a commit pointer with a listed name, as of a link to one, tools
            // read files that this tree does not hold.
            let unknown = link && (followed.incomplete || followed.outside.contains(&change.path));
            let submodule = listed && change.new_mode == COMMIT_POINTER_MODE;
            if unknown || submodule {
                outside.insert(change.path.clone());
            }
            if listed || pointer || leaves || followed.holds(&change.path) {
                flagged.push(change.path.clone());
            }
        }
        Ok(AutoRun {
            paths: flagged,
            incomplete: followed.incomplete,
            outside,
        })
    }

    /// The target of the link `id` as its bytes are. Of one that is longer
    /// than [`MAX_TARGET_BYTES`], one byte more than that.
    fn target(&self, id: &str) -> Result<Vec<u8>, String> {
        let limit = u64::try_from(MAX_TARGET_BYTES).unwrap_or(u64::MAX) + 1;
        self.stream(&["cat-file", "blob", id], |output| {
            let mut target = Vec::new();
            output.take(limit).read_to_end(&mut target)?;
            Ok(target)
        })
    }

    /// What the links with a listed name in the tree `tree` lead to inside it:
    /// a tool that follows `AGENTS.md` or `.githooks` reads those files. A link
    /// at or below one of them is followed in turn.
    fn followed(&self, tree: &str) -> Result<Followed, String> {
        let args = [
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            "--end-of-options",
            tree,
        ];
        let (links, pointers) = self.stream(&args, |output| {
            let mut links = BTreeMap::new();
            let mut pointers = HashSet::new();
            let mut listed = 0;
            while let Some(record) = field(output)? {
                // `mode type id`, tab, path.
                let tab = record
                    .iter()
                    .position(|byte| *byte == b'\t')
                    .ok_or_else(unreadable)?;
                let (head, path) = record.split_at(tab);
                let head = std::str::from_utf8(head).map_err(|_error| unreadable())?;
                if let Some(rest) = head.strip_prefix(SYMLINK_MODE) {
                    let id = rest.rsplit(' ').next().ok_or_else(unreadable)?;
                    listed = bounded(listed, path)?;
                    links.insert(path[1..].to_vec(), id.to_owned());
                } else if head.starts_with(COMMIT_POINTER_MODE) {
                    listed = bounded(listed, path)?;
                    pointers.insert(path[1..].to_vec());
                }
            }
            Ok((links, pointers))
        })?;
        let mut followed = Followed::default();
        let mut starts: VecDeque<&Vec<u8>> = links.keys().filter(|path| is_listed(path)).collect();
        let mut queued: HashSet<&Vec<u8>> = starts.iter().copied().collect();
        let mut targets = HashMap::new();
        while let Some(link) = starts.pop_front() {
            if queued.len() > MAX_LINKS_READ {
                followed.everything = true;
                followed.incomplete = true;
                break;
            }
            let tree = Tree {
                links: &links,
                pointers: &pointers,
            };
            let Some((reached, hops)) = self.resolve(link, &tree, &mut targets, &mut followed)?
            else {
                continue;
            };
            if reached.is_empty() {
                followed.everything |= hops > 0;
                continue;
            }
            let below = [reached.as_slice(), b"/"].concat();
            let further = links
                .get_key_value(&reached)
                .into_iter()
                .chain(
                    links
                        .range::<[u8], _>((Bound::Included(below.as_slice()), Bound::Unbounded))
                        .take_while(|(path, _)| path.starts_with(&below)),
                )
                .map(|(path, _)| path);
            for link in further {
                if queued.insert(link) {
                    starts.push_back(link);
                }
            }
            followed.paths.insert(reached);
        }
        Ok(followed)
    }

    /// The path `link` leads to through the links of the tree, empty for its
    /// root, and after how many of them; `None` when that is outside the
    /// tree, in a submodule, or cannot be followed. Each link passed goes into
    /// `followed`.
    fn resolve<'a>(
        &self,
        link: &[u8],
        tree: &Tree<'a>,
        targets: &mut HashMap<&'a String, Vec<u8>>,
        followed: &mut Followed,
    ) -> Result<Option<(Vec<u8>, usize)>, String> {
        let slash = link.iter().rposition(|byte| *byte == b'/');
        let (folder, name) = link.split_at(slash.map_or(0, |at| at + 1));
        // The path walked so far, kept joined: joining it anew for each
        // component would cost its square.
        let mut at = folder.strip_suffix(b"/").unwrap_or(folder).to_vec();
        let mut pending = VecDeque::from([name.to_vec()]);
        let mut passed = Vec::new();
        let mut hops = 0;
        let mut through_submodule = false;
        let to_the_end = loop {
            let Some(name) = pending.pop_front() else {
                break true;
            };
            match name.as_slice() {
                b"" | b"." => continue,
                b".." => {
                    // What lies outside the tree is nothing a change could name.
                    if at.is_empty() {
                        break false;
                    }
                    pop(&mut at);
                    continue;
                }
                name => {
                    if !at.is_empty() {
                        at.push(b'/');
                    }
                    at.extend_from_slice(name);
                }
            }
            if at.len() > MAX_TARGET_BYTES {
                break false;
            }
            // What lies in a submodule is another repository's, though `..`
            // can lead the way out of it again.
            through_submodule |= tree.pointers.contains(&at);
            let Some(id) = tree.links.get(&at) else {
                continue;
            };
            passed.push(at.clone());
            followed.paths.insert(at.clone());
            hops += 1;
            if hops > MAX_LINK_HOPS {
                break false;
            }
            if !targets.contains_key(id) {
                targets.insert(id, self.target(id)?);
            }
            // The system reads a target up to its first NUL.
            let target = targets[id]
                .split(|byte| *byte == 0)
                .next()
                .unwrap_or_default();
            if target.len() > MAX_TARGET_BYTES || target.starts_with(b"/") {
                break false;
            }
            pop(&mut at);
            for part in components(target).into_iter().rev() {
                pending.push_front(part);
            }
        };
        if !to_the_end || through_submodule {
            followed.outside.extend(passed);
        }
        Ok(to_the_end.then_some((at, hops)))
    }
}

/// Cuts the last component off `path`.
fn pop(path: &mut Vec<u8>) {
    let slash = path.iter().rposition(|byte| *byte == b'/');
    path.truncate(slash.unwrap_or(0));
}

/// The entries of a tree that a way through it can end at or go through.
struct Tree<'a> {
    /// Each link with the object that holds its target.
    links: &'a BTreeMap<Vec<u8>, String>,
    /// The commit pointers.
    pointers: &'a HashSet<Vec<u8>>,
}

/// The files and folders that listed links lead to.
#[derive(Debug, Default)]
struct Followed {
    paths: HashSet<Vec<u8>>,
    /// A link leads to the root, or there are too many to read.
    everything: bool,
    /// There are too many to read.
    incomplete: bool,
    /// The links on a way that left the tree, went through a submodule or
    /// could not be walked.
    outside: HashSet<Vec<u8>>,
}

impl Followed {
    /// Whether `path` is one of them or lies below one.
    fn holds(&self, path: &[u8]) -> bool {
        self.everything
            || self.paths.contains(path)
            || path
                .iter()
                .enumerate()
                .any(|(at, byte)| *byte == b'/' && self.paths.contains(&path[..at]))
    }
}

fn components(path: &[u8]) -> Vec<Vec<u8>> {
    path.split(|byte| *byte == b'/')
        .map(<[u8]>::to_vec)
        .collect()
}

fn is_listed(path: &[u8]) -> bool {
    path.split(|byte| *byte == b'/').any(|component| {
        AUTO_RUN_NAMES
            .iter()
            .any(|name| component.eq_ignore_ascii_case(name.as_bytes()))
    })
}

/// `listed` bytes of names with those of `path`, within the bound.
fn bounded(listed: usize, path: &[u8]) -> io::Result<usize> {
    let listed = listed.saturating_add(path.len());
    if listed > MAX_LISTED_BYTES {
        return Err(io::Error::other(
            "the file names are too long to list; resume the session, commit fewer files and stop it",
        ));
    }
    Ok(listed)
}

fn unreadable() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "git listed a tree unreadably")
}

/// The next NUL-terminated field, `None` at the end.
fn field(output: &mut dyn BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut field = Vec::new();
    if output.read_until(0, &mut field)? == 0 {
        return Ok(None);
    }
    if field.pop() != Some(0) {
        return Err(unreadable());
    }
    Ok(Some(field))
}

fn parse_change(header: &[u8], path: Vec<u8>) -> Option<Change> {
    let header = std::str::from_utf8(header).ok()?.strip_prefix(':')?;
    let mut parts = header.split(' ');
    let old_mode = parts.next()?.to_owned();
    let new_mode = parts.next()?.to_owned();
    let _old_id = parts.next()?;
    let new_id = parts.next()?.to_owned();
    Some(Change {
        old_mode,
        new_mode,
        new_id,
        path,
    })
}

/// Whether the symlink at `path` pointing to `target` may lead out of the
/// tree. A `..` after a name is one too: that name may itself be a link.
fn leaves_tree(path: &[u8], target: &[u8]) -> bool {
    // The system ends a target at a NUL, so what follows it hides where the
    // link leads.
    if target.len() > MAX_TARGET_BYTES || target.starts_with(b"/") || target.contains(&0) {
        return true;
    }
    let mut depth = path.split(|byte| *byte == b'/').count() - 1;
    let mut named = false;
    for component in target.split(|byte| *byte == b'/') {
        match component {
            b"" | b"." => {}
            b".." => {
                if named || depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            name => {
                named = true;
                if name.eq_ignore_ascii_case(b".git") {
                    return true;
                }
            }
        }
    }
    false
}

/// `word` as one word of a command a person pastes into a shell.
pub(super) fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/-:@".contains(&byte));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}
