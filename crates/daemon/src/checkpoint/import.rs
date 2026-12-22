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
//! no filter, line-ending conversion or hook touches it. Each change is
//! journaled; a failure part way and [`CodeImport::undo`] both revert it.

// Rust guideline compliant 2026-12-22

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use super::beneath::{components, Kind, Root};
use super::git::Git;
use super::manifest::CodeSection;
use super::snapshot::{
    delete_move_ref, inspect, move_ref, present_commits, read_bundle_header, records, TreeState,
    EXECUTABLE_MODE, FILE_MODE, GITLINK_MODE, LINK_MODE,
};
use super::staging::{Area, BUNDLE_PART};
use super::{validate_id, ContentError, Context, Scratch};
use crate::worktree::{
    admin_lock, git_command, run_admin_command, share_within, GIT_COMMAND_TIMEOUT,
};

/// Length of the id suffix of a renamed branch.
const SHORT_ID_LENGTH: usize = 8;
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
    /// The fingerprint sent away.
    pub sent: TreeState,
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

/// One change, with what reverting it needs.
#[derive(Debug)]
enum Step {
    MovedBranch {
        name: String,
        old: Option<String>,
        new: String,
    },
    AddedWorktree(PathBuf),
    CreatedFile(PathBuf, Vec<u8>),
    CreatedDirectory(PathBuf, Vec<u8>),
    RemovedFile(PathBuf, Vec<u8>, Entry),
    ReadIndex {
        worktree: PathBuf,
        previous_tree: String,
        intent_to_add: Vec<String>,
    },
}

/// The journal of an import. Dropping it keeps the import.
#[derive(Debug)]
pub struct CodeImport {
    context: Context,
    repo: PathBuf,
    scratch_parent: PathBuf,
    steps: Vec<Step>,
}

impl CodeImport {
    /// Reverts the import.
    ///
    /// # Errors
    ///
    /// The first failure; the remaining steps are still attempted.
    pub fn undo(mut self) -> Result<(), ContentError> {
        let scratch = Scratch::create(&self.scratch_parent)?;
        let git = Git::new(&self.context, &self.repo, scratch.path());
        let mut first = Ok(());
        while let Some(step) = self.steps.pop() {
            let reverted = revert(&git, step);
            if let Err(error) = &reverted {
                tracing::warn!(%error, "reverting a move import step failed");
            }
            first = first.and(reverted);
        }
        first
    }
}

fn revert(git: &Git<'_>, step: Step) -> Result<(), ContentError> {
    match step {
        Step::MovedBranch { name, old, new } => {
            let reference = format!("refs/heads/{name}");
            match old {
                Some(old) => git.run(&["update-ref", &reference, &old, &new]),
                None => git.run(&["update-ref", "-d", &reference, &new]),
            }
            .map(drop)
        }
        // The step is journaled before `worktree add`, which may have failed.
        Step::AddedWorktree(path) if !path.join(".git").exists() => Ok(()),
        Step::AddedWorktree(path) => remove_worktree(git, &path),
        Step::CreatedFile(worktree, path) => Root::open(&worktree)?.remove_file(&path),
        Step::CreatedDirectory(worktree, path) => {
            Root::open(&worktree)?.remove_empty_directory(&path)
        }
        Step::RemovedFile(worktree, path, entry) => {
            let tree = Tree::from([(path, entry)]);
            write_entries(git, &worktree, &tree, &mut Vec::new())
        }
        Step::ReadIndex {
            worktree,
            previous_tree,
            intent_to_add,
        } => restore_index(
            &Git::new(git.context(), &worktree, git.scratch()),
            &previous_tree,
            &intent_to_add,
        ),
    }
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

fn remove_worktree(git: &Git<'_>, path: &Path) -> Result<(), ContentError> {
    worktree_command(git, &["worktree", "remove", "--force"], path, &[])
}

/// Restores the code of a move into `request.repo`.
///
/// # Errors
///
/// `missing_prerequisite`, `broken_bundle`, `invalid_manifest`,
/// `unsafe_path`, `limit_exceeded`, `branch_exists` or `path_exists`, each
/// with the repository as it was apart from unreferenced objects; a git or
/// I/O failure after its changes are reverted.
pub fn import_code(
    context: &Context,
    request: &ImportRequest<'_>,
) -> Result<(Imported, CodeImport), ContentError> {
    validate_id(request.move_id, "move id")?;
    let scratch = Scratch::create(request.area.path())?;
    let git = Git::new(context, request.repo, scratch.path());
    let code = request.code;
    check_branch_name(&git, &code.branch)?;
    let bundle = check_bundle(&git, request)?;
    fetch_bundle(&git, &bundle, request.move_id)?;

    let mut journal = CodeImport {
        context: context.clone(),
        repo: request.repo.to_path_buf(),
        scratch_parent: request.area.path().to_path_buf(),
        steps: Vec::new(),
    };
    let applied = apply(&git, request, &mut journal);
    let cleared = delete_move_ref(&git, request.move_id);
    match applied.and_then(|imported| cleared.map(|()| imported)) {
        Ok(imported) => Ok((imported, journal)),
        Err(error) => {
            if let Err(undo) = journal.undo() {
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
fn check_bundle(git: &Git<'_>, request: &ImportRequest<'_>) -> Result<PathBuf, ContentError> {
    let part = &request.code.bundle;
    let bundle = request.area.part(BUNDLE_PART, part.size, &part.sha256)?;
    let header = read_bundle_header(&bundle)?;
    let expected = [(
        request.code.worktree_commit.clone(),
        move_ref(request.move_id),
    )];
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

fn fetch_bundle(git: &Git<'_>, bundle: &Path, move_id: &str) -> Result<(), ContentError> {
    let reference = move_ref(move_id);
    let bundle = bundle
        .to_str()
        .ok_or_else(|| ContentError::refused("unsafe_path", "the staging path is not UTF-8"))?;
    let broken = |error: ContentError| ContentError::refused("broken_bundle", error.to_string());
    git.run(&["bundle", "verify", "--quiet", bundle])
        .map_err(broken)?;
    // A ref left by an interrupted attempt of this move.
    delete_move_ref(git, move_id)?;
    let lock = admin_lock(git.repo(), &git.scope()).map_err(|message| ContentError::Git {
        command: "rev-parse".to_owned(),
        message,
    })?;
    let _shared =
        share_within(&lock, GIT_COMMAND_TIMEOUT).map_err(|message| ContentError::Git {
            command: "fetch".to_owned(),
            message,
        })?;
    git.run(&[
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-auto-maintenance",
        "--no-recurse-submodules",
        bundle,
        &format!("{reference}:{reference}"),
    ])
    .map(drop)
    .map_err(broken)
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

fn check_chain(git: &Git<'_>, code: &CodeSection) -> Result<(), ContentError> {
    for (commit, parent) in [
        (&code.worktree_commit, &code.index_commit),
        (&code.index_commit, &code.head),
    ] {
        let parents = git.line(&["rev-list", "--parents", "--max-count=1", commit])?;
        if parents.split(' ').skip(1).ne([parent.as_str()]) {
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
/// descending from the local branch.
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
) -> Result<(String, bool), ContentError> {
    validate_id(move_id, "move id")?;
    let scratch = Scratch::create(scratch_parent)?;
    let git = Git::new(context, repo, scratch.path());
    check_branch_name(&git, branch)?;
    choose_branch(&git, branch, head, move_id).map(|chosen| (chosen.name, chosen.renamed))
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

/// Whether rule 1 applies: the kept worktree still holds the branch with the
/// fingerprint sent away, and nothing the import creates is in its way.
fn kept_applies(
    git: &Git<'_>,
    request: &ImportRequest<'_>,
    worktree: &Tree,
) -> Result<bool, ContentError> {
    let Some(kept) = &request.destination.kept else {
        return Ok(false);
    };
    if kept.sent.branch != request.code.branch || !kept.path.join(".git").exists() {
        return Ok(false);
    }
    let now = match inspect(git.context(), &kept.path, git.scratch()) {
        Ok(inspection) => inspection.state,
        Err(ContentError::Blocked(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    if now != kept.sent {
        return Ok(false);
    }
    let sent = read_tree_entries(git, &kept.sent.worktree_tree)?;
    if !holds_what_it_replaces(git, &kept.path, &sent, worktree)? {
        return Ok(false);
    }
    let root = Root::open(&kept.path)?;
    for path in worktree.keys().filter(|path| !sent.contains_key(*path)) {
        // An ignored file has the name of a moved one; it is never overwritten.
        if root.kind(path)?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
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

fn apply(
    git: &Git<'_>,
    request: &ImportRequest<'_>,
    journal: &mut CodeImport,
) -> Result<Imported, ContentError> {
    let code = request.code;
    check_chain(git, code)?;
    let index = read_tree_entries(git, &code.index_commit)?;
    let worktree = read_tree_entries(git, &code.worktree_commit)?;
    check_size(git, &index)?;
    check_size(git, &worktree)?;

    let in_place = kept_applies(git, request, &worktree)?;
    if let Some(kept) = request.destination.kept.as_ref().filter(|_| in_place) {
        let sent = read_tree_entries(git, &kept.sent.worktree_tree)?;
        move_branch(
            git,
            journal,
            &code.branch,
            Some(&kept.sent.head),
            &code.head,
        )?;
        update_worktree(git, journal, &kept.path, &sent, &worktree)?;
        journal.steps.push(Step::ReadIndex {
            worktree: kept.path.clone(),
            previous_tree: kept.sent.index_tree.clone(),
            intent_to_add: kept.sent.intent_to_add.clone(),
        });
        set_index(git, &kept.path, code)?;
        return Ok(Imported {
            branch: code.branch.clone(),
            worktree: kept.path.clone(),
            in_place: true,
            renamed: false,
        });
    }

    let chosen = choose_branch(
        git,
        &request.code.branch,
        &request.code.head,
        request.move_id,
    )?;
    let path = (request.destination.new_worktree)(&chosen.name)
        .map_err(|message| ContentError::refused("unsafe_path", message))?;
    if path.symlink_metadata().is_ok() {
        return Err(ContentError::refused(
            "path_exists",
            "the new worktree path is taken",
        ));
    }
    move_branch(
        git,
        journal,
        &chosen.name,
        chosen.old.as_deref(),
        &code.head,
    )?;
    journal.steps.push(Step::AddedWorktree(path.clone()));
    worktree_command(
        git,
        &["worktree", "add", "--no-checkout", "--end-of-options"],
        &path,
        &[&chosen.name],
    )?;
    write_entries(git, &path, &worktree, &mut Vec::new())?;
    set_index(git, &path, code)?;
    Ok(Imported {
        branch: chosen.name,
        worktree: path,
        in_place: false,
        renamed: chosen.renamed,
    })
}

/// Points `branch` at `head`, only if it still is at `old`.
fn move_branch(
    git: &Git<'_>,
    journal: &mut CodeImport,
    branch: &str,
    old: Option<&str>,
    head: &str,
) -> Result<(), ContentError> {
    let zero = "0".repeat(head.len().max(SHA1_LENGTH));
    git.run(&[
        "update-ref",
        &format!("refs/heads/{branch}"),
        head,
        old.unwrap_or(&zero),
    ])?;
    journal.steps.push(Step::MovedBranch {
        name: branch.to_owned(),
        old: old.map(str::to_owned),
        new: head.to_owned(),
    });
    Ok(())
}

/// The directories above `path`, deepest first.
fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .rev()
        .filter(|(_, byte)| **byte == b'/')
        .map(|(end, _)| &path[..end])
}

/// Turns the files of `from` in `worktree` into those of `to`.
fn update_worktree(
    git: &Git<'_>,
    journal: &mut CodeImport,
    worktree: &Path,
    from: &Tree,
    to: &Tree,
) -> Result<(), ContentError> {
    let root = Root::open(worktree)?;
    for (path, entry) in from {
        if to.get(path) == Some(entry) {
            continue;
        }
        if entry.mode == GITLINK_MODE {
            root.remove_empty_directory(path)?;
            continue;
        }
        if matches!(root.kind(path)?, Some(Kind::File { .. } | Kind::Link)) {
            journal.steps.push(Step::RemovedFile(
                worktree.to_path_buf(),
                path.clone(),
                entry.clone(),
            ));
            root.remove_file(path)?;
            for parent in parents(path) {
                root.remove_empty_directory(parent)?;
            }
        }
    }
    let changed: Tree = to
        .iter()
        .filter(|(path, entry)| from.get(*path) != Some(*entry))
        .map(|(path, entry)| (path.clone(), entry.clone()))
        .collect();
    write_entries(git, worktree, &changed, &mut journal.steps)
}

/// Creates the files, links and submodule directories of `tree` in
/// `worktree`; nothing that exists is overwritten.
fn write_entries(
    git: &Git<'_>,
    worktree: &Path,
    tree: &Tree,
    steps: &mut Vec<Step>,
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
    for (path, entry) in tree {
        let mut created = Vec::new();
        let written = if entry.mode == GITLINK_MODE {
            root.create_directory(path, &mut created)
        } else {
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
            let written = if entry.mode == LINK_MODE {
                if size > MAX_LINK_BYTES {
                    return Err(broken());
                }
                let mut target = Vec::new();
                content
                    .read_to_end(&mut target)
                    .map_err(ContentError::io("read an object"))?;
                root.create_link(path, &target, &mut created)
                    .map(|()| steps.push(Step::CreatedFile(worktree.to_path_buf(), path.clone())))
            } else {
                let mode = if entry.mode == EXECUTABLE_MODE {
                    EXECUTABLE_MODE_BITS
                } else {
                    PLAIN_MODE_BITS
                };
                root.create_file(path, mode, &mut created)
                    .and_then(|mut file| {
                        steps.push(Step::CreatedFile(worktree.to_path_buf(), path.clone()));
                        std::io::copy(&mut content, &mut file)
                            .map(drop)
                            .map_err(ContentError::io("write a file"))
                    })
            };
            let mut newline = [0_u8; 1];
            contents
                .read_exact(&mut newline)
                .map_err(ContentError::io("read an object"))?;
            written
        };
        // Parents go below the file in the journal, so a revert removes the
        // file first and then its directories, deepest first.
        let at = steps
            .len()
            .saturating_sub(usize::from(written.is_ok() && entry.mode != GITLINK_MODE));
        let directories: Vec<Step> = created
            .into_iter()
            .map(|directory| Step::CreatedDirectory(worktree.to_path_buf(), directory))
            .collect();
        steps.splice(at..at, directories);
        written?;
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
