//! The source side of the code part: a fingerprint of a worktree, two commits
//! and a bundle.
//!
//! The work tree is read as raw bytes, so no filter or line-ending conversion
//! changes what arrives. The user's index is only copied, and no ref is written
//! in the person's repository. An LFS file whose content
//! matches its pointer is left behind; a changed one moves as raw content.

// Rust guideline compliant 2026-12-22

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::beneath::{Kind, Root};
use super::git::Git;
use super::manifest::{
    BundlePart, CodeSection, LeftBehind, PrivateFile, MAX_LISTED_NAMES, MAX_PRIVATE_FILES,
};
use super::staging::{Area, BUNDLE_PART};
use super::{hash_reader, sha256_hex, validate_id, Blocker, ContentError, Context, Scratch};

/// Where the ref a bundle carries for one move lives.
const REF_PREFIX: &str = "refs/pohunek/move/";
/// The ref the bundle carries.
const WORKTREE_REF: &str = "worktree";
/// Git mode of a submodule entry.
pub(super) const GITLINK_MODE: &str = "160000";
/// Git mode of a link entry.
pub(super) const LINK_MODE: &str = "120000";
/// Git mode of an executable entry.
pub(super) const EXECUTABLE_MODE: &str = "100755";
/// Git mode of a plain file entry.
pub(super) const FILE_MODE: &str = "100644";
/// The filter of large files.
const LFS_FILTER: &str = "lfs";
/// The first line of an LFS pointer.
const LFS_POINTER_PREFIX: &str = "version https://git-lfs.github.com/spec/v1";
/// An LFS pointer is shorter than this.
const MAX_LFS_POINTER_BYTES: u64 = 1024;
/// File names under which credentials are usually kept.
const CREDENTIAL_NAMES: [&str; 12] = [
    ".env",
    ".envrc",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".htpasswd",
    "credentials",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
];
/// Endings of key and credential files.
const CREDENTIAL_SUFFIXES: [&str; 8] = [
    ".env",
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".ppk",
    ".keystore",
    ".jks",
];
/// The permission bits of a file mode.
const PERMISSION_BITS: u32 = 0o777;
/// The bit that lets users outside the group read a file.
const OTHERS_READ: u32 = 0o004;
/// Most commits a target reports as present.
const MAX_HAVES: usize = 2048;
/// State files of a git operation in progress, which a move would drop.
const IN_PROGRESS: [&str; 6] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
];

/// The ref of `move_id` that holds the snapshot.
pub(super) fn move_ref(move_id: &str) -> String {
    format!("{REF_PREFIX}{move_id}/{WORKTREE_REF}")
}

/// The content of a worktree, as the object ids git gives it. Equal states
/// mean equal branch, commit, staged files and files on disk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeState {
    /// The checked out branch.
    pub branch: String,
    /// The commit of the branch.
    pub head: String,
    /// Tree of the staged state.
    pub index_tree: String,
    /// Tree of the files on disk, untracked ones included.
    pub worktree_tree: String,
    /// Paths added with `git add --intent-to-add`.
    pub intent_to_add: Vec<String>,
}

impl TreeState {
    /// The fingerprint in one value: two states are equal when their digests
    /// are.
    #[must_use]
    pub fn digest(&self) -> String {
        let fields = [
            &self.branch,
            &self.head,
            &self.index_tree,
            &self.worktree_tree,
        ];
        let mut bytes = Vec::new();
        for field in fields.into_iter().chain(&self.intent_to_add) {
            bytes.extend_from_slice(&(field.len() as u64).to_le_bytes());
            bytes.extend_from_slice(field.as_bytes());
        }
        sha256_hex(&bytes)
    }
}

/// How much of a worktree a scan reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Detail {
    /// The fingerprint; the rest of the inspection is empty.
    Fingerprint,
    /// Also what stays and what travels.
    Everything,
}

/// What a scan of a worktree found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspection {
    /// The fingerprint.
    pub state: TreeState,
    /// What a move does not carry.
    pub left_behind: LeftBehind,
    /// What the move has to carry.
    pub carried: Carried,
}

/// What the changes of a worktree add to what the repository's remotes have.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carried {
    /// Bytes of the changed and untracked files and of the unpushed commits.
    pub bytes: u64,
    /// The largest changed or untracked file and its size.
    pub largest: Option<(String, u64)>,
    /// Untracked files whose name is that of a credential.
    pub credentials: Vec<String>,
    /// The filter drivers this repository configures and applies to files of
    /// the worktree, whose content travels as it stands on disk.
    pub filters: Vec<String>,
    private: Vec<PrivateFile>,
}

/// The inputs of [`snapshot`].
#[derive(Debug)]
pub struct SnapshotRequest<'a> {
    /// The session's worktree.
    pub worktree: &'a Path,
    /// The move, which names the refs.
    pub move_id: &'a str,
    /// Commits the target reported through [`target_haves`].
    pub target_has: &'a [String],
    /// The worktree commit of an earlier capture that the target keeps. It is
    /// linked in when this repository still holds it, so that the bundle
    /// leaves out what it reaches.
    pub link: Option<&'a str>,
    /// Where the bundle part is written.
    pub area: &'a Area,
}

/// A captured worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The code section of the manifest.
    pub code: CodeSection,
    /// The fingerprint, for the way back.
    pub state: TreeState,
    /// What a move does not carry.
    pub left_behind: LeftBehind,
}

/// One entry of a tree about to be written.
#[derive(Debug, Clone)]
struct Entry {
    mode: &'static str,
    oid: String,
}

/// An entry of the index.
#[derive(Debug, Clone)]
struct Staged {
    mode: String,
    oid: String,
}

/// A file whose raw content still has to be written as an object.
struct Unhashed {
    path: Vec<u8>,
    mode: &'static str,
    source: PathBuf,
}

/// The names among `filters` for which `repo` configures no driver.
///
/// # Errors
///
/// A failure to read the configuration.
pub(crate) fn missing_filters(
    context: &Context,
    repo: &Path,
    scratch_parent: &Path,
    filters: &[String],
) -> Result<Vec<String>, ContentError> {
    let scratch = Scratch::create(scratch_parent)?;
    let configured = Git::new(context, repo, scratch.path()).filter_drivers()?;
    Ok(filters
        .iter()
        .filter(|filter| !configured.contains(*filter))
        .cloned()
        .collect())
}

/// Scans `worktree` without writing an object into its repository.
///
/// # Errors
///
/// [`ContentError::Blocked`] lists every reason the content cannot move.
pub fn inspect(
    context: &Context,
    worktree: &Path,
    scratch_parent: &Path,
) -> Result<Inspection, ContentError> {
    let scratch = Scratch::create(scratch_parent)?;
    scan(
        &Git::new(context, worktree, scratch.path()).without_writes()?,
        Detail::Everything,
    )
}

/// The [`TreeState`] alone, without writing an object.
pub(super) fn fingerprint(
    context: &Context,
    worktree: &Path,
    scratch_parent: &Path,
) -> Result<Inspection, ContentError> {
    let scratch = Scratch::create(scratch_parent)?;
    scan(
        &Git::new(context, worktree, scratch.path()).without_writes()?,
        Detail::Fingerprint,
    )
}

/// [`fingerprint`] that writes its objects into the repository, for an import
/// that reads them.
pub(super) fn inspect_keeping(
    context: &Context,
    worktree: &Path,
    scratch_parent: &Path,
) -> Result<Inspection, ContentError> {
    let scratch = Scratch::create(scratch_parent)?;
    scan(
        &Git::new(context, worktree, scratch.path()),
        Detail::Fingerprint,
    )
}

/// Captures `request.worktree` as two commits and a bundle part.
///
/// The bundle omits what is reachable from the commits the target has. It names
/// the captured commit `refs/pohunek/move/<move_id>/worktree`.
///
/// # Errors
///
/// [`ContentError::Blocked`] for content that cannot move, `limit_exceeded`
/// for a bundle above the part limit.
pub fn snapshot(
    context: &Context,
    request: &SnapshotRequest<'_>,
) -> Result<Snapshot, ContentError> {
    validate_id(request.move_id, "move id")?;
    let scratch = Scratch::create(request.area.path())?;
    let git = Git::new(context, request.worktree, scratch.path());
    let Inspection {
        state,
        left_behind,
        carried,
    } = scan(&git, Detail::Everything)?;
    let index_commit = commit(
        &git,
        &state.index_tree,
        &[&state.head],
        "pohunek move: index",
    )?;
    // A commit whose history lost an object is no base: the person may have
    // dropped what it builds on.
    let linked = request
        .link
        .filter(|link| {
            git.run(&["rev-list", "--objects", "--quiet", link, "--not", "--all"])
                .is_ok()
        })
        .map(str::to_owned);
    let mut parents = vec![index_commit.as_str()];
    parents.extend(linked.as_deref());
    // The id in the message gives every capture its own commit, and so its own
    // pack when it is kept: two sessions with the same content share none.
    let worktree_commit = commit(
        &git,
        &state.worktree_tree,
        &parents,
        &format!("pohunek move: work tree {}", request.move_id),
    )?;
    let reference = move_ref(request.move_id);

    let mut revisions = format!("{reference}\n");
    for have in present_commits(&git, request.target_has)?
        .into_iter()
        .chain(linked.clone())
    {
        revisions.push('^');
        revisions.push_str(&have);
        revisions.push('\n');
    }
    let bundle = scratch.path().join("bundle");
    let bundle_name = bundle
        .to_str()
        .ok_or_else(|| ContentError::refused("unsafe_path", "the staging path is not UTF-8"))?;
    let carrier = bundle_repository(&git, scratch.path())?;
    let carrier = Git::new(context, &carrier, scratch.path());
    carrier.run(&["update-ref", &reference, &worktree_commit])?;
    let revisions = carrier.input(revisions.as_bytes())?;
    carrier.run_with(
        &["bundle", "create", bundle_name, "--stdin"],
        Some(&revisions),
    )?;
    let header = read_bundle_header(&bundle)?;
    let (size, sha256) = std::fs::File::open(&bundle)
        .and_then(hash_reader)
        .map_err(ContentError::io("hash the bundle"))?;
    request.area.adopt(BUNDLE_PART, &bundle, size)?;

    Ok(Snapshot {
        code: CodeSection {
            branch: state.branch.clone(),
            head: state.head.clone(),
            index_commit,
            worktree_commit,
            linked,
            intent_to_add: state.intent_to_add.clone(),
            private: carried.private,
            bundle: BundlePart {
                size,
                sha256,
                prerequisites: header.prerequisites,
            },
        },
        state,
        left_behind,
    })
}

/// A bare repository in `scratch` that borrows the objects of `git`'s, where
/// the bundle gets its ref. The captured commit holds uncommitted files, and a
/// ref in the person's repository would outlive a daemon that dies here and be
/// sent by `push --mirror`.
fn bundle_repository(git: &Git<'_>, scratch: &Path) -> Result<PathBuf, ContentError> {
    let common =
        PathBuf::from(git.line(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?);
    let format = git.line(&["rev-parse", "--show-object-format"])?;
    let carrier = scratch.join("carrier.git");
    let name = carrier
        .to_str()
        .ok_or_else(|| ContentError::refused("unsafe_path", "the staging path is not UTF-8"))?;
    git.run(&[
        "init",
        "--bare",
        "--quiet",
        "--template=",
        &format!("--object-format={format}"),
        name,
    ])?;
    let mut objects = common.join("objects").into_os_string().into_vec();
    objects.push(b'\n');
    std::fs::create_dir_all(carrier.join("objects/info"))
        .and_then(|()| std::fs::write(carrier.join("objects/info/alternates"), objects))
        .map_err(ContentError::io("write the alternates"))?;
    match std::fs::copy(common.join("shallow"), carrier.join("shallow")) {
        Ok(_) => Ok(carrier),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(carrier),
        Err(error) => Err(ContentError::io("copy the shallow list")(error)),
    }
}

/// The commits `repo` holds, newest ref tips first, for the source to leave
/// out of the bundle.
///
/// # Errors
///
/// A git failure.
pub fn target_haves(
    context: &Context,
    repo: &Path,
    scratch_parent: &Path,
) -> Result<Vec<String>, ContentError> {
    let scratch = Scratch::create(scratch_parent)?;
    let git = Git::new(context, repo, scratch.path());
    let listing = git.run(&[
        "for-each-ref",
        "--sort=-committerdate",
        "--format=%(objecttype) %(objectname)",
        "refs/heads",
        "refs/remotes",
        "refs/tags",
    ])?;
    Ok(String::from_utf8_lossy(&listing)
        .lines()
        .filter_map(|line| line.strip_prefix("commit "))
        .take(MAX_HAVES)
        .map(str::to_owned)
        .collect())
}

/// Whether `oid` is shaped like a full object id.
pub(super) fn is_object_id(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64)
        && oid
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The ids among `candidates` that name a commit this repository has.
pub(super) fn present_commits(
    git: &Git<'_>,
    candidates: &[String],
) -> Result<Vec<String>, ContentError> {
    let asked: String = candidates
        .iter()
        .filter(|oid| is_object_id(oid))
        .take(MAX_HAVES)
        .flat_map(|oid| [oid.as_str(), "\n"])
        .collect();
    let input = git.input(asked.as_bytes())?;
    let answers = git.run_with(&["cat-file", "--batch-check"], Some(&input))?;
    Ok(String::from_utf8_lossy(&answers)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let oid = fields.next()?;
            (fields.next() == Some("commit")).then(|| oid.to_owned())
        })
        .collect())
}

/// The refs and prerequisites a bundle declares.
#[derive(Debug)]
pub(super) struct BundleHeader {
    pub(super) prerequisites: Vec<String>,
    pub(super) refs: Vec<(String, String)>,
    /// Where the pack starts.
    pub(super) pack_offset: u64,
}

/// Longest bundle header read.
const MAX_BUNDLE_HEADER_BYTES: u64 = 1024 * 1024;

pub(super) fn read_bundle_header(path: &Path) -> Result<BundleHeader, ContentError> {
    use std::io::{BufRead, Read};
    let broken = || ContentError::refused("broken_bundle", "the bundle header is malformed");
    let file = std::fs::File::open(path).map_err(ContentError::io("open the bundle"))?;
    let mut reader = std::io::BufReader::new(file.take(MAX_BUNDLE_HEADER_BYTES));
    let mut header = BundleHeader {
        prerequisites: Vec::new(),
        refs: Vec::new(),
        pack_offset: 0,
    };
    let mut line = Vec::new();
    let mut first = true;
    loop {
        line.clear();
        reader
            .read_until(b'\n', &mut line)
            .map_err(ContentError::io("read the bundle"))?;
        header.pack_offset += line.len() as u64;
        let Some(text) = line.strip_suffix(b"\n") else {
            return Err(broken());
        };
        let text = String::from_utf8_lossy(text);
        if first {
            if text != "# v2 git bundle" && text != "# v3 git bundle" {
                return Err(broken());
            }
            first = false;
        } else if text.is_empty() {
            return Ok(header);
        } else if let Some(prerequisite) = text.strip_prefix('-') {
            let oid = prerequisite.split(' ').next().unwrap_or_default();
            if !is_object_id(oid) {
                return Err(broken());
            }
            header.prerequisites.push(oid.to_owned());
        } else if !text.starts_with('@') {
            let (oid, name) = text.split_once(' ').ok_or_else(broken)?;
            if !is_object_id(oid) {
                return Err(broken());
            }
            header.refs.push((oid.to_owned(), name.to_owned()));
        }
    }
}

fn commit(
    git: &Git<'_>,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> Result<String, ContentError> {
    let mut arguments = vec!["commit-tree", "--no-gpg-sign", tree];
    for parent in parents {
        arguments.extend(["-p", parent]);
    }
    arguments.extend(["-m", message]);
    git.line(&arguments)
}

/// Splits NUL-terminated records.
pub(super) fn records(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
}

fn utf8_path(path: &[u8]) -> Result<String, ContentError> {
    String::from_utf8(path.to_vec()).map_err(|_not_utf8| {
        ContentError::Blocked(vec![Blocker {
            code: "path_not_utf8",
            path: Some(String::from_utf8_lossy(path).into_owned()),
        }])
    })
}

/// The branch and commit of the worktree, or the blockers that leave none.
fn branch_and_head(
    git: &Git<'_>,
    blockers: &mut Vec<Blocker>,
) -> Result<Option<(String, String)>, ContentError> {
    let block = |code| Blocker { code, path: None };
    let branch = git.probe(&["symbolic-ref", "-q", "--short", "HEAD"])?;
    let head = git.probe(&["rev-parse", "-q", "--verify", "HEAD^{commit}"])?;
    let git_dir = PathBuf::from(git.line(&["rev-parse", "--absolute-git-dir"])?);
    if IN_PROGRESS.iter().any(|name| git_dir.join(name).exists()) {
        blockers.push(block("git_operation_in_progress"));
    }
    if branch.is_none() {
        blockers.push(block("detached_head"));
    }
    if head.is_none() {
        blockers.push(block("no_commit"));
    }
    Ok(branch.zip(head))
}

/// A private copy of the worktree's index, with the original's modification
/// time, which git compares file times with.
fn copy_index(git: &Git<'_>) -> Result<PathBuf, ContentError> {
    let source =
        PathBuf::from(git.line(&["rev-parse", "--path-format=absolute", "--git-path", "index"])?);
    let copy = git.scratch_file();
    match std::fs::copy(&source, &copy) {
        Ok(_) => {
            let modified = std::fs::metadata(&source)
                .and_then(|metadata| metadata.modified())
                .map_err(ContentError::io("read the index time"))?;
            std::fs::File::options()
                .write(true)
                .open(&copy)
                .and_then(|file| file.set_modified(modified))
                .map_err(ContentError::io("set the index time"))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(ContentError::io("copy the index")(error)),
    }
    Ok(copy)
}

fn read_index(
    git: &Git<'_>,
    blockers: &mut Vec<Blocker>,
) -> Result<BTreeMap<Vec<u8>, Staged>, ContentError> {
    if !git.run(&["ls-files", "-u", "-z"])?.is_empty() {
        blockers.push(Blocker {
            code: "unmerged_paths",
            path: None,
        });
    }
    if records(&git.run(&["ls-files", "-v", "-z"])?)
        .any(|record| record.starts_with(b"S ") || record.starts_with(b"s "))
    {
        blockers.push(Blocker {
            code: "sparse_checkout",
            path: None,
        });
    }
    let mut staged = BTreeMap::new();
    for record in records(&git.run(&["ls-files", "-s", "-z"])?) {
        let broken = || ContentError::Git {
            command: "ls-files".to_owned(),
            message: "unreadable listing".to_owned(),
        };
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(broken)?;
        let fields = String::from_utf8_lossy(&record[..tab]);
        let mut fields = fields.split(' ');
        let mode = fields.next().ok_or_else(broken)?.to_owned();
        let oid = fields.next().ok_or_else(broken)?.to_owned();
        staged.insert(record[tab + 1..].to_vec(), Staged { mode, oid });
    }
    Ok(staged)
}

/// The tracked and untracked paths with a `filter` attribute, and its value.
fn filtered_paths(
    git: &Git<'_>,
    paths: &BTreeSet<Vec<u8>>,
) -> Result<BTreeMap<Vec<u8>, String>, ContentError> {
    let mut asked = Vec::new();
    for path in paths {
        asked.extend_from_slice(path);
        asked.push(0);
    }
    let input = git.input(&asked)?;
    let answers = git.run_with(&["check-attr", "-z", "--stdin", "filter"], Some(&input))?;
    let fields: Vec<&[u8]> = answers.split(|byte| *byte == 0).collect();
    Ok(fields
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|chunk| !matches!(chunk[2], b"unspecified" | b"unset" | b"set"))
        .map(|chunk| {
            (
                chunk[0].to_vec(),
                String::from_utf8_lossy(chunk[2]).into_owned(),
            )
        })
        .collect())
}

/// Whether the file holds exactly the content the pointer blob names.
fn matches_lfs_pointer(
    git: &Git<'_>,
    pointer: &str,
    file: std::fs::File,
) -> Result<bool, ContentError> {
    let size: u64 = git
        .line(&["cat-file", "-s", pointer])?
        .parse()
        .unwrap_or(u64::MAX);
    if size >= MAX_LFS_POINTER_BYTES {
        return Ok(false);
    }
    let text = git.run(&["cat-file", "blob", pointer])?;
    let text = String::from_utf8_lossy(&text);
    if !text.starts_with(LFS_POINTER_PREFIX) {
        return Ok(false);
    }
    let Some(expected) = text
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
    else {
        return Ok(false);
    };
    let (_, actual) = hash_reader(file).map_err(ContentError::io("hash a file"))?;
    Ok(actual == expected)
}

/// Whether the populated submodule at `path` of `git`'s worktree differs from
/// its recorded commit, nested submodules included.
///
/// Git never descends on its own: a run inside a submodule turns off only the
/// programs the configuration seen from its directory names, so every level
/// gets a run of its own.
fn submodule_is_dirty(git: &Git<'_>, path: &[u8], recorded: &str) -> Result<bool, ContentError> {
    let directory = git.repo().join(OsStr::from_bytes(path));
    if !directory.join(".git").exists() {
        return Ok(false);
    }
    let inside = Git::new(git.context(), &directory, git.scratch());
    let head = inside.probe(&["rev-parse", "-q", "--verify", "HEAD"])?;
    if head.as_deref() != Some(recorded) {
        return Ok(true);
    }
    let private = inside.with_index(copy_index(&inside)?);
    if !private
        .run(&["status", "--porcelain", "--ignore-submodules=all"])?
        .is_empty()
    {
        return Ok(true);
    }
    for (nested, entry) in read_index(&private, &mut Vec::new())? {
        if entry.mode != GITLINK_MODE {
            continue;
        }
        // Status hides a staged change of a nested commit too.
        let committed = private.probe(&[
            "rev-parse",
            "-q",
            "--verify",
            &format!("HEAD:{}", String::from_utf8_lossy(&nested)),
        ])?;
        if committed.as_deref() != Some(&entry.oid)
            || submodule_is_dirty(&private, &nested, &entry.oid)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The work tree entries: what is on disk for every tracked and untracked
/// path.
fn disk_entries(
    git: &Git<'_>,
    staged: &BTreeMap<Vec<u8>, Staged>,
    paths: &BTreeSet<Vec<u8>>,
    lfs: &BTreeSet<Vec<u8>>,
    unsent_lfs: &mut Vec<Vec<u8>>,
    blockers: &mut Vec<Blocker>,
) -> Result<BTreeMap<Vec<u8>, Entry>, ContentError> {
    let root = Root::open(git.repo())?;
    let mut entries = BTreeMap::new();
    let mut unhashed = Vec::new();
    for path in paths {
        let recorded = staged.get(path);
        if let Some(recorded) = recorded.filter(|entry| entry.mode == GITLINK_MODE) {
            if submodule_is_dirty(git, path, &recorded.oid)? {
                blockers.push(Blocker {
                    code: "dirty_submodule",
                    path: Some(String::from_utf8_lossy(path).into_owned()),
                });
            }
            entries.insert(
                path.clone(),
                Entry {
                    mode: GITLINK_MODE,
                    oid: recorded.oid.clone(),
                },
            );
            continue;
        }
        let source = git.repo().join(OsStr::from_bytes(path));
        match root.kind(path)? {
            // Deleted, or replaced by a directory whose files are listed
            // on their own.
            None | Some(Kind::Directory) => {}
            Some(Kind::Other) => blockers.push(Blocker {
                code: "special_file",
                path: Some(String::from_utf8_lossy(path).into_owned()),
            }),
            Some(Kind::Link) => {
                let target =
                    std::fs::read_link(&source).map_err(ContentError::io("read a link"))?;
                let copy = git.input(target.as_os_str().as_bytes())?;
                unhashed.push(Unhashed {
                    path: path.clone(),
                    mode: LINK_MODE,
                    source: copy,
                });
            }
            Some(Kind::File { executable }) => {
                let mode = if executable {
                    EXECUTABLE_MODE
                } else {
                    FILE_MODE
                };
                let unchanged_lfs = match recorded {
                    Some(recorded) if lfs.contains(path) => {
                        matches_lfs_pointer(git, &recorded.oid, root.open_file(path)?)?
                    }
                    _ => false,
                };
                match recorded {
                    Some(recorded) if unchanged_lfs => {
                        unsent_lfs.push(path.clone());
                        entries.insert(
                            path.clone(),
                            Entry {
                                mode,
                                oid: recorded.oid.clone(),
                            },
                        );
                    }
                    _ => unhashed.push(Unhashed {
                        path: path.clone(),
                        mode,
                        source,
                    }),
                }
            }
        }
    }
    let mut asked = Vec::new();
    for file in &unhashed {
        asked.extend(quote_line(file.source.as_os_str().as_bytes()));
        asked.push(b'\n');
    }
    let input = git.input(&asked)?;
    let mut hash = vec!["hash-object"];
    hash.extend(git.keeps_objects().then_some("-w"));
    hash.extend(["--no-filters", "--stdin-paths"]);
    let answers = git.run_with(&hash, Some(&input))?;
    let answers = String::from_utf8_lossy(&answers);
    let oids: Vec<&str> = answers.lines().collect();
    if oids.len() != unhashed.len() {
        return Err(ContentError::Git {
            command: "hash-object".to_owned(),
            message: "one object id per file was expected".to_owned(),
        });
    }
    for (file, oid) in unhashed.into_iter().zip(oids) {
        entries.insert(
            file.path,
            Entry {
                mode: file.mode,
                oid: oid.to_owned(),
            },
        );
    }
    Ok(entries)
}

/// One line of `hash-object --stdin-paths`, C-quoted when it has to be.
fn quote_line(path: &[u8]) -> Vec<u8> {
    let needs_quotes = path.starts_with(b"\"") || path.iter().any(|byte| *byte < b' ');
    if !needs_quotes {
        return path.to_vec();
    }
    let mut line = vec![b'"'];
    for &byte in path {
        match byte {
            b'"' | b'\\' => line.extend([b'\\', byte]),
            0..0x20 => line.extend(format!("\\{byte:03o}").into_bytes()),
            _ => line.push(byte),
        }
    }
    line.push(b'"');
    line
}

/// Writes the tree of `entries` through a private index.
fn write_tree(git: &Git<'_>, entries: &BTreeMap<Vec<u8>, Entry>) -> Result<String, ContentError> {
    let private = git.with_index(git.scratch_file());
    let mut info = Vec::new();
    for (path, entry) in entries {
        info.extend_from_slice(format!("{} {}\t", entry.mode, entry.oid).as_bytes());
        info.extend_from_slice(path);
        info.push(0);
    }
    let input = private.input(&info)?;
    private.run_with(&["update-index", "-z", "--index-info"], Some(&input))?;
    let mut write = vec!["write-tree"];
    // A scan that writes no blob has trees that name absent ones.
    write.extend((!private.keeps_objects()).then_some("--missing-ok"));
    private.line(&write)
}

fn static_mode(mode: &str) -> Option<&'static str> {
    [FILE_MODE, EXECUTABLE_MODE, LINK_MODE, GITLINK_MODE]
        .into_iter()
        .find(|known| *known == mode)
}

fn scan(git: &Git<'_>, detail: Detail) -> Result<Inspection, ContentError> {
    let mut blockers = Vec::new();
    let Some((branch, head)) = branch_and_head(git, &mut blockers)? else {
        return Err(ContentError::Blocked(blockers));
    };
    let private = git.with_index(copy_index(git)?);
    let staged = read_index(&private, &mut blockers)?;
    if !blockers.is_empty() {
        return Err(ContentError::Blocked(blockers));
    }
    let intent_to_add: BTreeSet<Vec<u8>> = records(&private.run(&[
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        // A run inside a submodule would use its filters; see
        // `submodule_is_dirty`.
        "--ignore-submodules=all",
        "--name-only",
        "--diff-filter=A",
        "-z",
    ])?)
    .map(<[u8]>::to_vec)
    .collect();

    let mut paths: BTreeSet<Vec<u8>> = staged.keys().cloned().collect();
    for path in records(&private.run(&["ls-files", "-z", "-o", "--exclude-standard"])?) {
        if path.ends_with(b"/") {
            blockers.push(Blocker {
                code: "nested_repository",
                path: Some(String::from_utf8_lossy(path).into_owned()),
            });
        } else {
            paths.insert(path.to_vec());
        }
    }
    let filtered = filtered_paths(&private, &paths)?;
    let lfs: BTreeSet<Vec<u8>> = filtered
        .iter()
        .filter(|(_, filter)| *filter == LFS_FILTER)
        .map(|(path, _)| path.clone())
        .collect();
    let mut unsent_lfs = Vec::new();
    let disk = disk_entries(
        &private,
        &staged,
        &paths,
        &lfs,
        &mut unsent_lfs,
        &mut blockers,
    )?;
    if !blockers.is_empty() {
        return Err(ContentError::Blocked(blockers));
    }

    let mut index = BTreeMap::new();
    for (path, entry) in &staged {
        if intent_to_add.contains(path) {
            continue;
        }
        let mode = static_mode(&entry.mode).ok_or_else(|| ContentError::Git {
            command: "ls-files".to_owned(),
            message: "unknown file mode".to_owned(),
        })?;
        index.insert(
            path.clone(),
            Entry {
                mode,
                oid: entry.oid.clone(),
            },
        );
    }

    let (left_behind, carried) = match detail {
        Detail::Fingerprint => Default::default(),
        Detail::Everything => {
            let left_behind = left_behind(git, &branch, &staged, &unsent_lfs)?;
            let mut carried = carried(git, &private, &disk, &intent_to_add)?;
            carried.filters = applied_filters(git, &filtered, unsent_lfs.len() < lfs.len())?;
            (left_behind, carried)
        }
    };
    Ok(Inspection {
        state: TreeState {
            branch,
            head,
            index_tree: write_tree(git, &index)?,
            worktree_tree: write_tree(git, &disk)?,
            intent_to_add: intent_to_add
                .iter()
                .map(|path| utf8_path(path))
                .collect::<Result<_, _>>()?,
        },
        left_behind,
        carried,
    })
}

/// What stays on this host when the worktree of `branch` moves.
fn left_behind(
    git: &Git<'_>,
    branch: &str,
    staged: &BTreeMap<Vec<u8>, Staged>,
    unsent_lfs: &[Vec<u8>],
) -> Result<LeftBehind, ContentError> {
    let ignored_listing = git.with_index(copy_index(git)?).run(&[
        "ls-files",
        "-z",
        "-o",
        "-i",
        "--exclude-standard",
        "--directory",
    ])?;
    let ignored: Vec<&[u8]> = records(&ignored_listing).collect();
    let names = |paths: &mut dyn Iterator<Item = &[u8]>| -> Vec<String> {
        paths
            .take(MAX_LISTED_NAMES)
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect()
    };
    Ok(LeftBehind {
        ignored_count: ignored.len() as u64,
        ignored: names(&mut ignored.iter().copied()),
        submodules: names(
            &mut staged
                .iter()
                .filter(|(_, entry)| entry.mode == GITLINK_MODE)
                .map(|(path, _)| path.as_slice()),
        ),
        lfs: names(&mut unsent_lfs.iter().map(Vec::as_slice)),
        stashes: told(stashes(git)),
        branches: told(unpushed_branches(git, branch)),
        submodule_commits: told(submodule_commits(git, staged)),
        ..LeftBehind::default()
    })
}

/// Of the filters on `filtered`, those this repository has a driver for.
/// Unchanged large files stay behind, so their filter is needed only for a
/// changed one.
fn applied_filters(
    git: &Git<'_>,
    filtered: &BTreeMap<Vec<u8>, String>,
    changed_lfs: bool,
) -> Result<Vec<String>, ContentError> {
    if filtered.is_empty() {
        return Ok(Vec::new());
    }
    let configured = git.filter_drivers()?;
    let applied: BTreeSet<&String> = filtered
        .values()
        .filter(|filter| *filter != LFS_FILTER || changed_lfs)
        .filter(|filter| configured.contains(*filter))
        .collect();
    Ok(applied.into_iter().cloned().collect())
}

/// How many stashes the repository holds.
fn stashes(git: &Git<'_>) -> Result<u64, ContentError> {
    if git
        .probe(&["rev-parse", "-q", "--verify", "refs/stash"])?
        .is_none()
    {
        return Ok(0);
    }
    let count = git.line(&["rev-list", "--walk-reflogs", "--count", "refs/stash"])?;
    Ok(count.parse().unwrap_or_default())
}

/// What stays is only told to the person: a list git cannot make is left out,
/// and never stops a move. The failure is not logged in detail, which may name
/// branches and paths.
fn told<T: Default>(listed: Result<T, ContentError>) -> T {
    listed.unwrap_or_else(|_unread| {
        tracing::warn!("a list of what a move leaves behind cannot be made");
        T::default()
    })
}

/// The local branches other than `moved` with a commit no remote has.
fn unpushed_branches(git: &Git<'_>, moved: &str) -> Result<Vec<String>, ContentError> {
    let unpushed = git.run(&["rev-list", "--branches", "--not", "--remotes"])?;
    let unpushed: BTreeSet<&[u8]> = unpushed.split(|byte| *byte == b'\n').collect();
    let tips = git.run(&[
        "for-each-ref",
        "--format=%(objectname) %(refname:short)",
        "refs/heads",
    ])?;
    Ok(String::from_utf8_lossy(&tips)
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(tip, branch)| *branch != moved && unpushed.contains(tip.as_bytes()))
        .map(|(_, branch)| branch.to_owned())
        .take(MAX_LISTED_NAMES)
        .collect())
}

fn has_unpushed(git: &Git<'_>, revision: &str) -> Result<bool, ContentError> {
    Ok(!git
        .run(&["rev-list", "--max-count=1", revision, "--not", "--remotes"])?
        .is_empty())
}

/// The populated submodules whose commit no remote of theirs has.
fn submodule_commits(
    git: &Git<'_>,
    staged: &BTreeMap<Vec<u8>, Staged>,
) -> Result<Vec<String>, ContentError> {
    let mut found = Vec::new();
    for (path, _) in staged
        .iter()
        .filter(|(_, entry)| entry.mode == GITLINK_MODE)
    {
        let directory = git.repo().join(OsStr::from_bytes(path));
        if found.len() == MAX_LISTED_NAMES || !directory.join(".git").exists() {
            continue;
        }
        if has_unpushed(&Git::new(git.context(), &directory, git.scratch()), "HEAD")? {
            found.push(String::from_utf8_lossy(path).into_owned());
        }
    }
    Ok(found)
}

/// Sizes the changed and untracked files of the worktree and the commits no
/// remote has, and notes which of those files are closed to others or named
/// like a credential.
fn carried(
    git: &Git<'_>,
    private: &Git<'_>,
    disk: &BTreeMap<Vec<u8>, Entry>,
    intent_to_add: &BTreeSet<Vec<u8>>,
) -> Result<Carried, ContentError> {
    let untracked = private.run(&["ls-files", "-z", "-o", "--exclude-standard"])?;
    let untracked: BTreeSet<&[u8]> = records(&untracked)
        .chain(intent_to_add.iter().map(Vec::as_slice))
        .collect();
    let changed = private.run(&[
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=all",
        "--name-only",
        "-z",
        "HEAD",
    ])?;
    let changed: BTreeSet<&[u8]> = records(&changed).chain(untracked.iter().copied()).collect();

    let unpushed = git.line(&[
        "rev-list",
        "--objects",
        "--disk-usage",
        "HEAD",
        "--not",
        "--remotes",
    ])?;
    let mut carried = Carried {
        bytes: unpushed.parse().unwrap_or_default(),
        ..Carried::default()
    };
    for path in changed {
        let Some(entry) = disk.get(path) else {
            continue;
        };
        if entry.mode == GITLINK_MODE {
            continue;
        }
        let metadata = std::fs::symlink_metadata(git.repo().join(OsStr::from_bytes(path)))
            .map_err(ContentError::io("read a file's size"))?;
        let name = || String::from_utf8_lossy(path).into_owned();
        carried.bytes = carried.bytes.saturating_add(metadata.len());
        if carried
            .largest
            .as_ref()
            .is_none_or(|(_, size)| *size < metadata.len())
        {
            carried.largest = Some((name(), metadata.len()));
        }
        if untracked.contains(path)
            && carried.credentials.len() < MAX_LISTED_NAMES
            && is_credential_name(path)
        {
            carried.credentials.push(name());
        }
        let mode = metadata.mode() & PERMISSION_BITS;
        if entry.mode != LINK_MODE && mode & OTHERS_READ == 0 {
            if carried.private.len() == MAX_PRIVATE_FILES {
                return Err(ContentError::Blocked(vec![Blocker {
                    code: "too_many_private_files",
                    path: None,
                }]));
            }
            carried.private.push(PrivateFile {
                path: utf8_path(path)?,
                mode,
            });
        }
    }
    Ok(carried)
}

/// Whether the file name of `path` is one under which credentials are usually
/// kept. The file is never read.
fn is_credential_name(path: &[u8]) -> bool {
    let name = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    let template = [".example", ".sample", ".template", ".dist", ".pub"]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    !template
        && (CREDENTIAL_NAMES.contains(&name.as_str())
            || name.starts_with(".env.")
            || CREDENTIAL_SUFFIXES
                .iter()
                .any(|suffix| name.ends_with(suffix))
            || (Path::new(&name)
                .extension()
                .is_some_and(|extension| extension == "json")
                && (name.starts_with("credentials") || name.contains("service-account"))))
}

impl TreeState {
    /// The SHA-256 of the state's fields.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut text = String::new();
        for field in [
            &self.branch,
            &self.head,
            &self.index_tree,
            &self.worktree_tree,
        ]
        .into_iter()
        .chain(&self.intent_to_add)
        {
            text.push_str(field);
            text.push('\0');
        }
        sha256_hex(text.as_bytes())
    }
}
