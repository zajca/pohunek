//! The target side of the code part.
//!
//! Everything that can refuse the content runs before the first change. The
//! branch of the moved session is chosen by the first rule that applies:
//!
//! 1. the session's own kept worktree holds it and still has the fingerprint
//!    that was sent away: that worktree is updated in place;
//! 2. the branch is absent, or is an ancestor of the moved commit and not
//!    checked out: the name is used;
//! 3. otherwise `<branch>-moved-<short id>` is created. A foreign ref is never
//!    moved.
//!
//! The worktree is written from the objects directly, without a checkout, so
//! no filter, line-ending conversion or hook touches it.
//!
//! Every change is named in a [`CodePlan`] before the first one is made, so a
//! failure part way, [`CodeImport::undo`] and a daemon that restarts in the
//! middle all revert the same way. Reverting tolerates a change that was never
//! made or is reverted already.

// Rust guideline compliant 2026-12-22

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::beneath::{components, Kind, Root};
use super::git::Git;
use super::keep::{bundled_pack, keep_pack, remove_keeps};
use super::manifest::CodeSection;
use super::snapshot::{
    inspect, inspect_keeping, move_ref, present_commits, read_bundle_header, records, Inspection,
    TreeState, EXECUTABLE_MODE, FILE_MODE, GITLINK_MODE, LINK_MODE,
};
use super::staging::{Area, BUNDLE_PART};
use super::{validate_id, ContentError, Context, Scratch};
use crate::worktree::{canonical_or_original, git_command, run_admin_command};

/// Length of the id suffix of a renamed branch.
const SHORT_ID_LENGTH: usize = 8;
/// The permission bits of a file mode.
const PERMISSION_BITS: u32 = 0o777;
/// The bits that concern the owner of a file.
const OWNER_BITS: u32 = 0o700;
/// Starts the message of the `.keep` file of an import.
const KEEP_PREFIX: &str = "pohunek import ";
/// The all-zero id that makes `update-ref` require a new ref.
const SHA1_LENGTH: usize = 40;
/// Longest link target written.
const MAX_LINK_BYTES: u64 = 4096;
/// Mode bits asked for a new file; the umask applies.
const PLAIN_MODE_BITS: u32 = 0o666;
/// Mode bits asked for a new executable file; the umask applies.
const EXECUTABLE_MODE_BITS: u32 = 0o777;

/// The worktree the session left on this host when it moved away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptWorktree {
    /// Its path.
    pub path: PathBuf,
    /// [`TreeState::digest`] of what was sent away.
    pub sent_digest: String,
}

/// Where the content goes.
pub struct Destination<'a> {
    /// The path of a new worktree for a branch name.
    pub new_worktree: &'a dyn Fn(&str) -> Result<PathBuf, String>,
    /// This session's kept worktree, when it has one.
    pub kept: Option<KeptWorktree>,
}

impl std::fmt::Debug for Destination<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Destination")
            .field("kept", &self.kept)
            .finish_non_exhaustive()
    }
}

/// The inputs of [`import_code`].
#[derive(Debug)]
pub struct ImportRequest<'a> {
    /// The registered repository on this host.
    pub repo: &'a Path,
    /// The move, which names the refs.
    pub move_id: &'a str,
    /// The manifest's code section.
    pub code: &'a CodeSection,
    /// The area that holds the bundle part.
    pub area: &'a Area,
    /// The prepared commit this host has recorded for the session, the only
    /// one the manifest may link to.
    pub prepared: Option<&'a str>,
    /// The commits are kept in `repo` already and no bundle came.
    pub kept: bool,
    /// Where the content goes.
    pub destination: Destination<'a>,
}

/// What the import made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    /// The branch now checked out in the worktree.
    pub branch: String,
    /// The worktree.
    pub worktree: PathBuf,
    /// Whether the kept worktree was updated.
    pub in_place: bool,
    /// Whether the branch got a new name.
    pub renamed: bool,
}

/// An entry of a validated tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    mode: String,
    oid: String,
}

type Tree = BTreeMap<Vec<u8>, Entry>;

/// Every change an import makes, as written down before the first one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodePlan {
    repo: PathBuf,
    move_id: String,
    branch: BranchPlan,
    worktree: WorktreePlan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BranchPlan {
    name: String,
    old: Option<String>,
    new: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PlannedEntry {
    path: Vec<u8>,
    mode: String,
    oid: String,
    /// Permission bits of the file as it was, for an entry that is put back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bits: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum WorktreePlan {
    /// A worktree the import adds.
    New { path: PathBuf },
    /// The kept worktree, updated where it stands.
    InPlace {
        path: PathBuf,
        previous_tree: String,
        previous_intent_to_add: Vec<String>,
        /// Files and links replaced or dropped, as they were.
        removed: Vec<PlannedEntry>,
        /// Submodule directories dropped.
        removed_modules: Vec<Vec<u8>>,
        /// Files and links written.
        written: Vec<PlannedEntry>,
        /// Directories the writes create.
        directories: Vec<Vec<u8>>,
        /// Files that stay and lose permissions, with the bits they have.
        #[serde(default)]
        narrowed: Vec<(Vec<u8>, u32)>,
    },
}

impl CodePlan {
    /// The worktree the import writes.
    #[must_use]
    pub fn worktree(&self) -> &Path {
        match &self.worktree {
            WorktreePlan::New { path } | WorktreePlan::InPlace { path, .. } => path,
        }
    }

    /// Reverts whatever part of the plan was carried out.
    ///
    /// A branch or file that holds neither what was there before nor what the
    /// import writes belongs to somebody else and stays.
    ///
    /// # Errors
    ///
    /// The first failure; the remaining changes are still reverted.
    pub fn undo(&self, context: &Context, scratch_parent: &Path) -> Result<(), ContentError> {
        let scratch = Scratch::create(scratch_parent)?;
        let git = Git::new(context, &self.repo, scratch.path());
        // A daemon that ended under the import left the pack kept.
        release_keep(&git, &format!("{KEEP_PREFIX}{}", self.move_id));
        let results = [self.undo_worktree(&git), self.undo_branch(&git)];
        let mut first = Ok(());
        for reverted in results {
            if let Err(error) = &reverted {
                tracing::warn!(%error, "reverting a move import failed");
            }
            first = first.and(reverted);
        }
        first
    }

    fn undo_branch(&self, git: &Git<'_>) -> Result<(), ContentError> {
        let BranchPlan { name, old, new } = &self.branch;
        let tip = branch_tip(git, name)?;
        if tip == *old {
            return Ok(());
        }
        if tip.as_deref() != Some(new) {
            tracing::warn!(
                branch = %name,
                "a branch of a move import holds another commit; it stays"
            );
            return Ok(());
        }
        let reference = format!("refs/heads/{name}");
        match old {
            Some(old) => git.run(&["update-ref", &reference, old, new]),
            None => git.run(&["update-ref", "-d", &reference, new]),
        }
        .map(drop)
    }

    fn undo_worktree(&self, git: &Git<'_>) -> Result<(), ContentError> {
        match &self.worktree {
            WorktreePlan::New { path } => remove_added_worktree(git, path),
            WorktreePlan::InPlace {
                path,
                previous_tree,
                previous_intent_to_add,
                removed,
                removed_modules,
                written,
                directories,
                narrowed,
            } => {
                if !path.join(".git").exists() {
                    return Ok(());
                }
                revert_files(git, path, removed, removed_modules, written, directories)?;
                let root = Root::open(path)?;
                for (file, bits) in narrowed {
                    set_bits(&root, file, *bits)?;
                }
                restore_index(
                    &Git::new(git.context(), path, git.scratch()),
                    previous_tree,
                    previous_intent_to_add,
                )
            }
        }
    }
}

/// An import that was carried out. Dropping it keeps the import.
#[derive(Debug)]
pub struct CodeImport {
    context: Context,
    scratch_parent: PathBuf,
    plan: CodePlan,
}

impl CodeImport {
    /// Reverts the import.
    ///
    /// # Errors
    ///
    /// See [`CodePlan::undo`].
    pub fn undo(self) -> Result<(), ContentError> {
        self.plan.undo(&self.context, &self.scratch_parent)
    }
}

/// How a path of a kept worktree compares with an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Absent,
    /// Exactly the entry.
    Whole,
    /// A file that holds only the start of the entry: a write was cut off.
    Part,
    Other,
}

fn compare(
    git: &Git<'_>,
    root: &Root,
    worktree: &Path,
    entry: &PlannedEntry,
) -> Result<Found, ContentError> {
    let kind = root.kind(&entry.path)?;
    Ok(match kind {
        None => Found::Absent,
        Some(Kind::Link) if entry.mode == LINK_MODE => {
            let relative = Path::new(std::ffi::OsStr::from_bytes(&entry.path));
            let target = std::fs::read_link(worktree.join(relative))
                .map_err(ContentError::io("read a link"))?;
            if target.as_os_str().as_bytes() == blob(git, &entry.oid)?.as_slice() {
                Found::Whole
            } else {
                Found::Other
            }
        }
        Some(Kind::File { executable }) if entry.mode != LINK_MODE => {
            let mut content = Vec::new();
            root.open_file(&entry.path)?
                .take(git.context().limits.max_staging_bytes)
                .read_to_end(&mut content)
                .map_err(ContentError::io("read a kept file"))?;
            let expected = blob(git, &entry.oid)?;
            if content == expected && executable == (entry.mode == EXECUTABLE_MODE) {
                Found::Whole
            } else if content.len() < expected.len() && expected.starts_with(&content) {
                Found::Part
            } else {
                Found::Other
            }
        }
        Some(_) => Found::Other,
    })
}

/// The content of a blob, whose size the staging limit already bounds.
fn blob(git: &Git<'_>, oid: &str) -> Result<Vec<u8>, ContentError> {
    let content = git.run_to_file(&["cat-file", "blob", oid], None)?;
    std::fs::read(content).map_err(ContentError::io("read an object"))
}

/// Puts the files of a kept worktree back.
fn revert_files(
    git: &Git<'_>,
    worktree: &Path,
    removed: &[PlannedEntry],
    removed_modules: &[Vec<u8>],
    written: &[PlannedEntry],
    directories: &[Vec<u8>],
) -> Result<(), ContentError> {
    let root = Root::open(worktree)?;
    for entry in written {
        // A replaced file that was never touched still holds the old entry.
        let old = removed.iter().find(|old| old.path == entry.path);
        if old
            .map(|old| compare(git, &root, worktree, old))
            .transpose()?
            == Some(Found::Whole)
        {
            continue;
        }
        match compare(git, &root, worktree, entry)? {
            Found::Whole | Found::Part => root.remove_file(&entry.path)?,
            Found::Absent => {}
            Found::Other => {
                if root.kind(&entry.path)? != Some(Kind::Directory) {
                    tracing::warn!("a file of a move import holds other content; it stays");
                }
            }
        }
    }
    let mut deepest: Vec<&Vec<u8>> = directories.iter().collect();
    deepest.sort();
    for directory in deepest.into_iter().rev() {
        root.remove_empty_directory(directory)?;
    }
    let mut restored = Tree::new();
    let mut bits = BTreeMap::new();
    for entry in removed {
        let restore = match compare(git, &root, worktree, entry)? {
            Found::Absent => true,
            Found::Part => {
                root.remove_file(&entry.path)?;
                true
            }
            Found::Whole | Found::Other => false,
        };
        if restore {
            bits.extend(entry.bits.map(|bits| (entry.path.clone(), bits)));
            restored.insert(
                entry.path.clone(),
                Entry {
                    mode: entry.mode.clone(),
                    oid: entry.oid.clone(),
                },
            );
        }
    }
    write_entries(git, worktree, &restored, &bits)?;
    let mut created = Vec::new();
    for module in removed_modules {
        root.create_directory(module, &mut created)?;
    }
    Ok(())
}

fn worktree_command(
    git: &Git<'_>,
    args: &[&str],
    path: &Path,
    tail: &[&str],
) -> Result<(), ContentError> {
    let failed = |message: String| ContentError::Git {
        command: "worktree".to_owned(),
        message,
    };
    let scope = git.scope();
    let mut command = git_command(git.repo(), &scope).map_err(failed)?;
    command.args(args).arg(path).args(tail);
    run_admin_command(git.repo(), &scope, command).map_err(failed)
}

/// Removes the worktree an import added, or started to add, at `path`.
fn remove_added_worktree(git: &Git<'_>, path: &Path) -> Result<(), ContentError> {
    let listing = git.run(&["worktree", "list", "--porcelain", "-z"])?;
    let resolved = canonical_or_original(path);
    let registered = records(&listing)
        .filter_map(|record| record.strip_prefix(b"worktree "))
        .any(|listed| {
            let listed = Path::new(std::ffi::OsStr::from_bytes(listed));
            listed == path || listed == resolved
        });
    if registered {
        // Forced twice: an add that was cut off leaves its entry locked.
        return worktree_command(
            git,
            &["worktree", "remove", "--force", "--force"],
            path,
            &[],
        );
    }
    // Without an entry only an empty directory is this import's.
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ContentError::io("remove an added worktree")(error)),
    }
}

/// Restores the code of a move into `request.repo`.
///
/// # Errors
///
/// See [`import_code_journaled`].
pub fn import_code(
    context: &Context,
    request: &ImportRequest<'_>,
) -> Result<(Imported, CodeImport), ContentError> {
    import_code_journaled(context, request, &mut |_plan| Ok(()))
}

/// [`import_code`] that hands the plan to `journal` before the first change.
///
/// # Errors
///
/// `missing_prerequisite`, `broken_bundle`, `invalid_manifest`,
/// `unsafe_path`, `limit_exceeded`, `branch_exists` or `path_exists`, each
/// with the repository as it was apart from unreferenced objects; the error of
/// `journal`; a git or I/O failure after the changes are reverted.
pub fn import_code_journaled(
    context: &Context,
    request: &ImportRequest<'_>,
    journal: &mut dyn FnMut(&CodePlan) -> Result<(), ContentError>,
) -> Result<(Imported, CodeImport), ContentError> {
    validate_id(request.move_id, "move id")?;
    let scratch = Scratch::create(request.area.path())?;
    let git = Git::new(context, request.repo, scratch.path());
    let code = request.code;
    check_branch_name(&git, &code.branch)?;
    let keep = format!("{KEEP_PREFIX}{}", request.move_id);
    if request.kept {
        // The objects are already here, held by a kept pack.
        let needed = [
            code.head.clone(),
            code.index_commit.clone(),
            code.worktree_commit.clone(),
        ];
        if present_commits(&git, &needed)?.len() != needed.len() {
            return Err(ContentError::refused(
                "missing_prerequisite",
                "the repository no longer holds the prepared state",
            ));
        }
    } else {
        let bundle = check_bundle(&git, code, request.area, request.move_id)?;
        if let Err(error) = receive_bundle(&git, &bundle, code, &keep) {
            release_keep(&git, &keep);
            return Err(error);
        }
    }

    let planned = plan(&git, request).and_then(|(plan, imported)| {
        journal(&plan)?;
        Ok((plan, imported))
    });
    let (plan, imported) = match planned {
        Ok(planned) => planned,
        Err(error) => {
            release_keep(&git, &keep);
            return Err(error);
        }
    };
    let import = CodeImport {
        context: context.clone(),
        scratch_parent: request.area.path().to_path_buf(),
        plan,
    };
    let applied = apply(&git, request, &import.plan);
    // The branch and the index hold the objects from here on.
    release_keep(&git, &keep);
    match applied {
        Ok(()) => Ok((imported, import)),
        Err(error) => {
            if let Err(undo) = import.undo() {
                tracing::warn!(error = %undo, "reverting a failed move import failed");
            }
            Err(error)
        }
    }
}

fn check_branch_name(git: &Git<'_>, branch: &str) -> Result<(), ContentError> {
    let refused = || ContentError::refused("invalid_manifest", "the branch name is invalid");
    if branch.starts_with('-') || branch.starts_with('+') {
        return Err(refused());
    }
    git.run(&["check-ref-format", &format!("refs/heads/{branch}")])
        .map(drop)
        .map_err(|_invalid| refused())
}

/// Checks the bundle part against the manifest and the repository.
pub(super) fn check_bundle(
    git: &Git<'_>,
    code: &CodeSection,
    area: &Area,
    move_id: &str,
) -> Result<PathBuf, ContentError> {
    let part = &code.bundle;
    let bundle = area.part(BUNDLE_PART, part.size, &part.sha256)?;
    let header = read_bundle_header(&bundle)?;
    let expected = [(code.worktree_commit.clone(), move_ref(move_id))];
    if header.refs != expected || header.prerequisites != part.prerequisites {
        return Err(ContentError::refused(
            "broken_bundle",
            "the bundle does not carry what the manifest names",
        ));
    }
    if present_commits(git, &part.prerequisites)?.len() != part.prerequisites.len() {
        return Err(ContentError::refused(
            "missing_prerequisite",
            "the repository lacks a commit the bundle builds on",
        ));
    }
    Ok(bundle)
}

/// Takes the pack of a checked bundle into the repository, held by a `.keep`
/// file. No ref is written: the captured commit holds uncommitted files.
///
/// `index-pack --strict` checks every object and every link, which a fetch from
/// a bundle leaves out on older git. No repository lock is taken, because it
/// reads no worktree and a large pack takes minutes.
fn receive_bundle(
    git: &Git<'_>,
    bundle: &Path,
    code: &CodeSection,
    message: &str,
) -> Result<(), ContentError> {
    let broken = |error: ContentError| ContentError::refused("broken_bundle", error.to_string());
    let pack = bundled_pack(git, bundle)?;
    keep_pack(git, &pack, message, &["--fix-thin", "--strict"]).map_err(broken)?;
    let mut revisions = vec![
        "rev-list",
        "--objects",
        "--quiet",
        &code.worktree_commit,
        "--not",
    ];
    revisions.extend(code.bundle.prerequisites.iter().map(String::as_str));
    revisions.extend(code.linked.as_deref());
    git.run(&revisions).map(drop).map_err(broken)
}

/// Releases the `.keep` file of an import; one that stays only keeps a pack
/// from being repacked.
fn release_keep(git: &Git<'_>, message: &str) {
    if let Err(error) = remove_keeps(git, |held| held == message) {
        tracing::warn!(%error, "releasing the pack of a move import failed");
    }
}

/// The entries of the tree of `commit`, each with a safe path.
fn read_tree_entries(git: &Git<'_>, commit: &str) -> Result<Tree, ContentError> {
    let private = git.with_index(git.scratch_file());
    // Git itself refuses names it protects, such as `.git` in any spelling a
    // file system would accept for it.
    private
        .run(&["read-tree", commit])
        .map_err(|error| ContentError::refused("unsafe_path", error.to_string()))?;
    let listing = git.run(&["ls-tree", "-r", "-z", "--full-tree", commit])?;
    // A name holding `/` lists like a nested path, so the tree built from the
    // listing in an empty index differs from the received one. `read-tree`
    // caches the received ids, which is why its index cannot tell.
    let rebuilt = git.with_index(git.scratch_file());
    let input = rebuilt.input(&listing)?;
    rebuilt.run_with(&["update-index", "-z", "--index-info"], Some(&input))?;
    if rebuilt.line(&["write-tree"])? != git.line(&["rev-parse", &format!("{commit}^{{tree}}")])? {
        return Err(ContentError::refused(
            "unsafe_path",
            "a tree holds an entry name that is not one path component",
        ));
    }
    let mut tree = Tree::new();
    for record in records(&listing) {
        let broken = || ContentError::refused("broken_bundle", "a tree entry is unreadable");
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(broken)?;
        let fields = String::from_utf8_lossy(&record[..tab]);
        let mut fields = fields.split(' ');
        let mode = fields.next().ok_or_else(broken)?.to_owned();
        let oid = fields.nth(1).ok_or_else(broken)?.to_owned();
        if ![FILE_MODE, EXECUTABLE_MODE, LINK_MODE, GITLINK_MODE].contains(&mode.as_str()) {
            return Err(broken());
        }
        let path = &record[tab + 1..];
        if components(path)?
            .iter()
            .any(|part| part.eq_ignore_ascii_case(".git"))
        {
            return Err(ContentError::refused(
                "unsafe_path",
                String::from_utf8_lossy(path),
            ));
        }
        tree.insert(path.to_vec(), Entry { mode, oid });
    }
    Ok(tree)
}

/// Refuses a manifest that links anything but `prepared`. The name in the
/// manifest is compared, never trusted.
pub(super) fn check_link(code: &CodeSection, prepared: Option<&str>) -> Result<(), ContentError> {
    if code.linked.is_some() && code.linked.as_deref() != prepared {
        return Err(ContentError::refused(
            "unexpected_link",
            "the manifest links a commit this host has not prepared",
        ));
    }
    Ok(())
}

pub(super) fn check_chain(git: &Git<'_>, code: &CodeSection) -> Result<(), ContentError> {
    let mut of_worktree = vec![code.index_commit.as_str()];
    of_worktree.extend(code.linked.as_deref());
    for (commit, expected) in [
        (&code.worktree_commit, of_worktree),
        (&code.index_commit, vec![code.head.as_str()]),
    ] {
        let parents = git.line(&["rev-list", "--parents", "--max-count=1", commit])?;
        if parents.split(' ').skip(1).ne(expected) {
            return Err(ContentError::refused(
                "broken_bundle",
                "the move commits do not follow the manifest",
            ));
        }
    }
    Ok(())
}

fn check_size(git: &Git<'_>, tree: &Tree) -> Result<(), ContentError> {
    let asked: String = tree
        .values()
        .filter(|entry| entry.mode != GITLINK_MODE)
        .flat_map(|entry| [entry.oid.as_str(), "\n"])
        .collect();
    let input = git.input(asked.as_bytes())?;
    let sizes = git.run_with(&["cat-file", "--batch-check=%(objectsize)"], Some(&input))?;
    let total = String::from_utf8_lossy(&sizes)
        .lines()
        .try_fold(0_u64, |total, line| {
            line.parse::<u64>()
                .ok()
                .map(|size| total.saturating_add(size))
        })
        .ok_or_else(|| ContentError::refused("broken_bundle", "an object is missing"))?;
    if total > git.context().limits.max_staging_bytes {
        return Err(ContentError::refused(
            "limit_exceeded",
            "the work tree is above its size limit",
        ));
    }
    Ok(())
}

/// Branches checked out in any worktree of the repository.
fn checked_out_branches(git: &Git<'_>) -> Result<Vec<String>, ContentError> {
    let listing = git.run(&["worktree", "list", "--porcelain", "-z"])?;
    Ok(records(&listing)
        .filter_map(|record| record.strip_prefix(b"branch refs/heads/"))
        .map(|branch| String::from_utf8_lossy(branch).into_owned())
        .collect())
}

fn branch_tip(git: &Git<'_>, branch: &str) -> Result<Option<String>, ContentError> {
    git.probe(&[
        "rev-parse",
        "-q",
        "--verify",
        &format!("refs/heads/{branch}^{{commit}}"),
    ])
}

/// The branch to create or move, its current commit, and whether it is new
/// in name.
struct Chosen {
    name: String,
    old: Option<String>,
    renamed: bool,
}

/// The branch an import of `branch` at `head` would check out on this host, and
/// whether that is a new name. A `head` the repository lacks counts as not
/// descending from the local branch. A `kept` worktree that still holds the
/// branch as it was sent away keeps the name.
///
/// # Errors
///
/// An invalid branch name, a new name that exists already, or a git failure.
pub fn planned_branch(
    context: &Context,
    repo: &Path,
    scratch_parent: &Path,
    branch: &str,
    head: &str,
    move_id: &str,
    kept: Option<&KeptWorktree>,
) -> Result<(String, bool), ContentError> {
    validate_id(move_id, "move id")?;
    let scratch = Scratch::create(scratch_parent)?;
    let git = Git::new(context, repo, scratch.path());
    check_branch_name(&git, branch)?;
    if let Some(kept) = kept {
        if unchanged(&git, kept, inspect)?.is_some_and(|state| state.branch == branch) {
            return Ok((branch.to_owned(), false));
        }
    }
    choose_branch(&git, branch, head, move_id).map(|chosen| (chosen.name, chosen.renamed))
}

/// The present state of the kept worktree, when it is still what was sent.
fn unchanged(
    git: &Git<'_>,
    kept: &KeptWorktree,
    scan: fn(&Context, &Path, &Path) -> Result<Inspection, ContentError>,
) -> Result<Option<TreeState>, ContentError> {
    if !kept.path.join(".git").exists() {
        return Ok(None);
    }
    let now = match scan(git.context(), &kept.path, git.scratch()) {
        Ok(inspection) => inspection.state,
        Err(ContentError::Blocked(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok((now.digest() == kept.sent_digest).then_some(now))
}

fn choose_branch(
    git: &Git<'_>,
    branch: &str,
    head: &str,
    move_id: &str,
) -> Result<Chosen, ContentError> {
    let wanted = |old| Chosen {
        name: branch.to_owned(),
        old,
        renamed: false,
    };
    let Some(tip) = branch_tip(git, branch)? else {
        return Ok(wanted(None));
    };
    let ancestor = matches!(
        git.probe(&["merge-base", "--is-ancestor", &tip, head]),
        Ok(Some(_))
    );
    if ancestor && !checked_out_branches(git)?.iter().any(|held| held == branch) {
        return Ok(wanted(Some(tip)));
    }
    let skip = move_id.len().saturating_sub(SHORT_ID_LENGTH);
    let name = format!("{}-moved-{}", branch, move_id[skip..].to_ascii_lowercase());
    if branch_tip(git, &name)?.is_some() {
        return Err(ContentError::refused(
            "branch_exists",
            format!("the branch {name} exists already"),
        ));
    }
    Ok(Chosen {
        name,
        old: None,
        renamed: true,
    })
}

/// The state of the kept worktree when rule 1 applies: it still holds the
/// branch as sent away, and nothing the import creates is in its way.
fn kept_applies(
    git: &Git<'_>,
    request: &ImportRequest<'_>,
    worktree: &Tree,
) -> Result<Option<(PathBuf, TreeState, Tree)>, ContentError> {
    let Some(kept) = &request.destination.kept else {
        return Ok(None);
    };
    let Some(now) = unchanged(git, kept, inspect_keeping)? else {
        return Ok(None);
    };
    if now.branch != request.code.branch {
        return Ok(None);
    }
    let sent = read_tree_entries(git, &now.worktree_tree)?;
    if !holds_what_it_replaces(git, &kept.path, &sent, worktree)? {
        return Ok(None);
    }
    let root = Root::open(&kept.path)?;
    for path in worktree.keys().filter(|path| !sent.contains_key(*path)) {
        // An ignored file has the name of a moved one; it is never overwritten.
        if root.kind(path)?.is_some() {
            return Ok(None);
        }
    }
    Ok(Some((kept.path.clone(), now, sent)))
}

/// Whether every file the update would replace or remove holds exactly the
/// object sent away, so that an undo restores it.
///
/// A large file whose pointer was sent holds its content on disk instead.
fn holds_what_it_replaces(
    git: &Git<'_>,
    kept: &Path,
    sent: &Tree,
    moved: &Tree,
) -> Result<bool, ContentError> {
    let root = Root::open(kept)?;
    let inside = Git::new(git.context(), kept, git.scratch());
    for (path, entry) in sent {
        if moved.get(path) == Some(entry) || !matches!(root.kind(path)?, Some(Kind::File { .. })) {
            continue;
        }
        let content = git.scratch_file();
        File::create(&content)
            .and_then(|mut copy| {
                let mut file = root.open_file(path).map_err(std::io::Error::other)?;
                std::io::copy(&mut file, &mut copy)
            })
            .map_err(ContentError::io("read a kept file"))?;
        let content = content
            .to_str()
            .ok_or_else(|| ContentError::refused("unsafe_path", "the staging path is not UTF-8"))?;
        if inside.line(&["hash-object", "--no-filters", content])? != entry.oid {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Chooses where the content goes and names every change, making none.
fn plan(git: &Git<'_>, request: &ImportRequest<'_>) -> Result<(CodePlan, Imported), ContentError> {
    let code = request.code;
    check_link(code, request.prepared)?;
    check_chain(git, code)?;
    let index = read_tree_entries(git, &code.index_commit)?;
    let worktree = read_tree_entries(git, &code.worktree_commit)?;
    check_size(git, &index)?;
    check_size(git, &worktree)?;
    let planned = |branch: BranchPlan, worktree: WorktreePlan| CodePlan {
        repo: request.repo.to_path_buf(),
        move_id: request.move_id.to_owned(),
        branch,
        worktree,
    };

    if let Some((path, now, sent)) = kept_applies(git, request, &worktree)? {
        let branch = BranchPlan {
            name: code.branch.clone(),
            old: Some(now.head.clone()),
            new: code.head.clone(),
        };
        let imported = Imported {
            branch: code.branch.clone(),
            worktree: path.clone(),
            in_place: true,
            renamed: false,
        };
        let update = plan_update(path, &now, &sent, &worktree, &private_bits(code))?;
        return Ok((planned(branch, update), imported));
    }

    let chosen = choose_branch(git, &code.branch, &code.head, request.move_id)?;
    let path = (request.destination.new_worktree)(&chosen.name)
        .map_err(|message| ContentError::refused("unsafe_path", message))?;
    if path.symlink_metadata().is_ok() {
        return Err(ContentError::refused(
            "path_exists",
            "the new worktree path is taken",
        ));
    }
    let branch = BranchPlan {
        name: chosen.name.clone(),
        old: chosen.old,
        new: code.head.clone(),
    };
    let imported = Imported {
        branch: chosen.name,
        worktree: path.clone(),
        in_place: false,
        renamed: chosen.renamed,
    };
    Ok((planned(branch, WorktreePlan::New { path }), imported))
}

/// The changes that turn the files of `from` in the kept worktree into those
/// of `to`.
fn plan_update(
    path: PathBuf,
    now: &TreeState,
    from: &Tree,
    to: &Tree,
    private: &BTreeMap<Vec<u8>, u32>,
) -> Result<WorktreePlan, ContentError> {
    let root = Root::open(&path)?;
    let planned = |file: &Vec<u8>, entry: &Entry, bits: Option<u32>| PlannedEntry {
        path: file.clone(),
        mode: entry.mode.clone(),
        oid: entry.oid.clone(),
        bits,
    };
    let mut removed = Vec::new();
    let mut removed_modules = Vec::new();
    for (file, entry) in from {
        if to.get(file) == Some(entry) {
            continue;
        }
        if entry.mode == GITLINK_MODE {
            removed_modules.push(file.clone());
        } else {
            match root.kind(file)? {
                Some(Kind::File { .. }) => {
                    removed.push(planned(file, entry, Some(bits_of(&root, file)?)));
                }
                Some(Kind::Link) => removed.push(planned(file, entry, None)),
                _ => {}
            }
        }
    }
    let mut written = Vec::new();
    let mut directories = BTreeSet::new();
    for (file, entry) in to {
        if from.get(file) == Some(entry) {
            continue;
        }
        let own = (entry.mode == GITLINK_MODE).then_some(file.as_slice());
        if own.is_none() {
            written.push(planned(file, entry, None));
        }
        for directory in own.into_iter().chain(parents(file)) {
            if root.kind(directory)? != Some(Kind::Directory) {
                directories.insert(directory.to_vec());
            }
        }
    }
    let mut narrowed = Vec::new();
    for file in private
        .keys()
        .filter(|file| from.get(*file) == to.get(*file))
    {
        if matches!(root.kind(file)?, Some(Kind::File { .. })) {
            narrowed.push((file.clone(), bits_of(&root, file)?));
        }
    }
    Ok(WorktreePlan::InPlace {
        path,
        narrowed,
        previous_tree: now.index_tree.clone(),
        previous_intent_to_add: now.intent_to_add.clone(),
        removed,
        removed_modules,
        written,
        directories: directories.into_iter().collect(),
    })
}

/// Carries out `plan`.
fn apply(git: &Git<'_>, request: &ImportRequest<'_>, plan: &CodePlan) -> Result<(), ContentError> {
    let code = request.code;
    let BranchPlan { name, old, new } = &plan.branch;
    let zero = "0".repeat(new.len().max(SHA1_LENGTH));
    git.run(&[
        "update-ref",
        &format!("refs/heads/{name}"),
        new,
        old.as_deref().unwrap_or(&zero),
    ])?;
    let worktree = read_tree_entries(git, &code.worktree_commit)?;
    let private = private_bits(code);
    match &plan.worktree {
        WorktreePlan::New { path } => {
            worktree_command(
                git,
                &["worktree", "add", "--no-checkout", "--end-of-options"],
                path,
                &[name],
            )?;
            write_entries(git, path, &worktree, &private)?;
        }
        WorktreePlan::InPlace {
            path,
            removed,
            removed_modules,
            written,
            narrowed,
            ..
        } => {
            let root = Root::open(path)?;
            for module in removed_modules {
                root.remove_empty_directory(module)?;
            }
            for entry in removed {
                root.remove_file(&entry.path)?;
                for parent in parents(&entry.path) {
                    root.remove_empty_directory(parent)?;
                }
            }
            // The submodule directories of the moved tree are not written
            // entries of the plan; creating one that exists changes nothing.
            let changed: Tree = worktree
                .into_iter()
                .filter(|(file, entry)| {
                    entry.mode == GITLINK_MODE
                        || written.iter().any(|planned| planned.path == *file)
                })
                .collect();
            write_entries(git, path, &changed, &private)?;
            for (file, bits) in narrowed {
                // Permissions are only taken away; the owner's stay.
                let kept = private.get(file).copied().unwrap_or(*bits);
                set_bits(&root, file, bits & (kept | OWNER_BITS))?;
            }
        }
    }
    set_index(git, plan.worktree(), code)
}

/// The directories above `path`, deepest first.
fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .rev()
        .filter(|(_, byte)| **byte == b'/')
        .map(|(end, _)| &path[..end])
}

/// The files the source kept closed to others, with their permission bits.
fn private_bits(code: &CodeSection) -> BTreeMap<Vec<u8>, u32> {
    code.private
        .iter()
        .map(|file| (file.path.as_bytes().to_vec(), file.mode))
        .collect()
}

fn bits_of(root: &Root, path: &[u8]) -> Result<u32, ContentError> {
    root.open_file(path)?
        .metadata()
        .map(|metadata| metadata.permissions().mode() & PERMISSION_BITS)
        .map_err(ContentError::io("read a file's permissions"))
}

fn set_bits(root: &Root, path: &[u8], bits: u32) -> Result<(), ContentError> {
    if root.kind(path)?.is_none() {
        return Ok(());
    }
    root.open_file(path)?
        .set_permissions(std::fs::Permissions::from_mode(bits))
        .map_err(ContentError::io("set a file's permissions"))
}

/// Creates the files, links and submodule directories of `tree` in
/// `worktree`; nothing that exists is overwritten. A file named in `bits` is
/// created with those permissions, never with more.
fn write_entries(
    git: &Git<'_>,
    worktree: &Path,
    tree: &Tree,
    bits: &BTreeMap<Vec<u8>, u32>,
) -> Result<(), ContentError> {
    let root = Root::open(worktree)?;
    let asked: String = tree
        .values()
        .filter(|entry| entry.mode != GITLINK_MODE)
        .flat_map(|entry| [entry.oid.as_str(), "\n"])
        .collect();
    let input = git.input(asked.as_bytes())?;
    let contents = git.run_to_file(&["cat-file", "--batch"], Some(&input))?;
    let mut contents =
        BufReader::new(File::open(contents).map_err(ContentError::io("open the objects"))?);
    let broken = || ContentError::refused("broken_bundle", "an object is unreadable");
    let mut created = Vec::new();
    for (path, entry) in tree {
        if entry.mode == GITLINK_MODE {
            root.create_directory(path, &mut created)?;
            continue;
        }
        let mut header = String::new();
        contents
            .read_line(&mut header)
            .map_err(ContentError::io("read an object"))?;
        let size: u64 = header
            .trim_end()
            .rsplit(' ')
            .next()
            .and_then(|size| size.parse().ok())
            .ok_or_else(broken)?;
        let mut content = (&mut contents).take(size);
        if entry.mode == LINK_MODE {
            if size > MAX_LINK_BYTES {
                return Err(broken());
            }
            let mut target = Vec::new();
            content
                .read_to_end(&mut target)
                .map_err(ContentError::io("read an object"))?;
            root.create_link(path, &target, &mut created)?;
        } else {
            let mode = bits
                .get(path)
                .copied()
                .unwrap_or(if entry.mode == EXECUTABLE_MODE {
                    EXECUTABLE_MODE_BITS
                } else {
                    PLAIN_MODE_BITS
                });
            let mut file = root.create_file(path, mode, &mut created)?;
            std::io::copy(&mut content, &mut file).map_err(ContentError::io("write a file"))?;
        }
        let mut newline = [0_u8; 1];
        contents
            .read_exact(&mut newline)
            .map_err(ContentError::io("read an object"))?;
    }
    Ok(())
}

/// Reads `tree` into the index of the worktree `git` runs in, and marks the
/// intent-to-add paths again.
fn restore_index(git: &Git<'_>, tree: &str, intent_to_add: &[String]) -> Result<(), ContentError> {
    git.run(&["read-tree", tree])?;
    if !intent_to_add.is_empty() {
        let mut args = vec!["add", "--intent-to-add", "--force", "--"];
        args.extend(intent_to_add.iter().map(String::as_str));
        let mut literal = vec!["--literal-pathspecs"];
        literal.append(&mut args);
        git.run(&literal)?;
    }
    // Exit 1 only says that files differ from the index, which they may.
    git.probe(&["update-index", "-q", "--refresh"]).map(drop)
}

fn set_index(git: &Git<'_>, worktree: &Path, code: &CodeSection) -> Result<(), ContentError> {
    restore_index(
        &Git::new(git.context(), worktree, git.scratch()),
        &format!("{}^{{tree}}", code.index_commit),
        &code.intent_to_add,
    )
}
