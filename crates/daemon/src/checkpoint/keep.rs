//! Packs that hold a prepared capture without any ref.
//!
//! A prepared commit holds uncommitted files. A ref would show them to
//! `log --all` and send them with `push --mirror`, so the objects are held by a
//! pack with a `.keep` file instead: git neither lists nor sends them, and
//! `gc` and `repack` leave them in place. Removing the `.keep` file gives them
//! back to git, which drops them when it next collects. No pack is ever
//! deleted here.
//!
//! The message of a `.keep` file names the session and the checkpoint that own
//! it. A file with any other content is never touched, so the caller records a
//! preparation before it keeps anything and can release it after a crash.

// Rust guideline compliant 2026-12-22

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::git::Git;
use super::import::{check_bundle, check_chain, check_link};
use super::manifest::CodeSection;
use super::snapshot::{is_object_id, read_bundle_header};
use super::staging::Area;
use super::{validate_id, ContentError, Context, Scratch};
use crate::worktree::{admin_lock, share_within, GIT_COMMAND_TIMEOUT};

/// The first words of every message this module writes.
const MESSAGE_PREFIX: &str = "pohunek preparation";
/// A `.keep` file of this module is shorter than this.
const MAX_MESSAGE_BYTES: u64 = 512;

/// Who owns a kept pack.
#[derive(Debug, Clone, Copy)]
pub struct Preparation<'a> {
    /// The session that is prepared.
    pub session_id: &'a str,
    /// The checkpoint, which is also the move id of its capture.
    pub checkpoint_id: &'a str,
}

impl Preparation<'_> {
    fn message(&self) -> Result<String, ContentError> {
        validate_id(self.session_id, "session id")?;
        validate_id(self.checkpoint_id, "checkpoint id")?;
        Ok(format!(
            "{MESSAGE_PREFIX} {} {}",
            self.session_id, self.checkpoint_id
        ))
    }
}

/// Keeps what `code` adds over its branch commit and its link in `repo`, the
/// repository it was captured from.
///
/// # Errors
///
/// A git or I/O failure.
pub fn keep_captured(
    context: &Context,
    repo: &Path,
    scratch_parent: &Path,
    preparation: Preparation<'_>,
    code: &CodeSection,
) -> Result<(), ContentError> {
    let message = preparation.message()?;
    let scratch = Scratch::create(scratch_parent)?;
    let git = Git::new(context, repo, scratch.path());
    let mut revisions = format!("{}\n", code.worktree_commit);
    for base in std::iter::once(code.head.as_str()).chain(code.linked.as_deref()) {
        revisions.push('^');
        revisions.push_str(base);
        revisions.push('\n');
    }
    let revisions = git.input(revisions.as_bytes())?;
    let pack = git.run_to_file(
        &["pack-objects", "--revs", "--stdout", "-q"],
        Some(&revisions),
    )?;
    keep_pack(&git, &pack, &message, &[])
}

/// Takes the bundle part of `code` into `repo` as a kept pack, without a ref.
/// `prepared` is the commit this host has recorded for the session, the only
/// one `code` may link to.
///
/// # Errors
///
/// `unexpected_link`, `missing_prerequisite`, `broken_bundle` or
/// `limit_exceeded`, with nothing kept; a git or I/O failure.
pub fn keep_bundle(
    context: &Context,
    repo: &Path,
    preparation: Preparation<'_>,
    code: &CodeSection,
    area: &Area,
    prepared: Option<&str>,
) -> Result<(), ContentError> {
    let message = preparation.message()?;
    check_link(code, prepared)?;
    let scratch = Scratch::create(area.path())?;
    let git = Git::new(context, repo, scratch.path());
    let bundle = check_bundle(&git, code, area, preparation.checkpoint_id)?;
    let pack = bundled_pack(&git, &bundle)?;
    keep_pack(&git, &pack, &message, &["--fix-thin", "--strict"])
        .map_err(|error| ContentError::refused("broken_bundle", error.to_string()))?;
    let complete = check_chain(&git, code).and_then(|()| {
        git.run(&["rev-list", "--objects", "--quiet", &code.worktree_commit])
            .map(drop)
            .map_err(|error| ContentError::refused("broken_bundle", error.to_string()))
    });
    if complete.is_err() {
        if let Err(error) = remove_keeps(&git, |held| held == message) {
            tracing::warn!(%error, "releasing a refused preparation failed");
        }
    }
    complete
}

/// Whether `repo` holds `commit` with everything it reaches. A person may have
/// dropped what a kept pack builds on.
///
/// # Errors
///
/// A failure to run git.
pub fn holds_commit(
    context: &Context,
    repo: &Path,
    scratch_parent: &Path,
    commit: &str,
) -> Result<bool, ContentError> {
    let scratch = Scratch::create(scratch_parent)?;
    Ok(Git::new(context, repo, scratch.path())
        // What a ref reaches is whole already.
        .run(&["rev-list", "--objects", "--quiet", commit, "--not", "--all"])
        .is_ok())
}

/// Releases the kept packs of `session_id` whose checkpoint `released` names.
///
/// # Errors
///
/// A git or I/O failure.
pub fn release_kept(
    context: &Context,
    repo: &Path,
    scratch_parent: &Path,
    session_id: &str,
    released: impl Fn(&str) -> bool,
) -> Result<(), ContentError> {
    validate_id(session_id, "session id")?;
    let scratch = Scratch::create(scratch_parent)?;
    let owned = format!("{MESSAGE_PREFIX} {session_id} ");
    remove_keeps(&Git::new(context, repo, scratch.path()), |held| {
        held.strip_prefix(&owned).is_some_and(&released)
    })
}

/// The pack a checked bundle carries behind its header, as a file of its own.
fn bundled_pack(git: &Git<'_>, bundle: &Path) -> Result<PathBuf, ContentError> {
    let offset = read_bundle_header(bundle)?.pack_offset;
    let pack = git.scratch_file();
    let mut source = File::open(bundle).map_err(ContentError::io("open the bundle"))?;
    source
        .seek(SeekFrom::Start(offset))
        .map_err(ContentError::io("read the bundle"))?;
    let mut target = File::create(&pack).map_err(ContentError::io("write a pack"))?;
    std::io::copy(&mut source, &mut target).map_err(ContentError::io("write a pack"))?;
    Ok(pack)
}

/// Indexes `pack` into the repository, held by `message` from the first moment.
fn keep_pack(
    git: &Git<'_>,
    pack: &Path,
    message: &str,
    extra: &[&str],
) -> Result<(), ContentError> {
    let failed = |message: String| ContentError::Git {
        command: "index-pack".to_owned(),
        message,
    };
    let lock = admin_lock(git.repo(), &git.scope()).map_err(failed)?;
    let _shared = share_within(&lock, GIT_COMMAND_TIMEOUT).map_err(failed)?;
    let keep = format!("--keep={message}");
    let mut args = vec!["index-pack", "--stdin"];
    args.extend_from_slice(extra);
    args.push(&keep);
    let printed = String::from_utf8_lossy(&git.run_with(&args, Some(pack))?)
        .trim()
        .to_owned();
    let name = printed
        .split_once('\t')
        .map(|(_, name)| name)
        .filter(|name| is_object_id(name))
        .ok_or_else(|| failed("it printed no pack name".to_owned()))?;
    let file = pack_directory(git)?.join(format!("pack-{name}.keep"));
    // Git leaves an existing `.keep` file as it is, so the pack is only ours
    // when the file says so.
    if held_message(&file)?.as_deref() == Some(message) {
        Ok(())
    } else {
        Err(failed("another holder keeps the same pack".to_owned()))
    }
}

fn pack_directory(git: &Git<'_>) -> Result<PathBuf, ContentError> {
    git.line(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "objects/pack",
    ])
    .map(PathBuf::from)
}

/// The message of a `.keep` file that could be one of this module's.
fn held_message(file: &Path) -> Result<Option<String>, ContentError> {
    let opened = match File::open(file) {
        Ok(opened) => opened,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ContentError::io("open a keep file")(error)),
    };
    let mut bytes = Vec::new();
    opened
        .take(MAX_MESSAGE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(ContentError::io("read a keep file"))?;
    Ok(String::from_utf8(bytes)
        .ok()
        .map(|text| text.trim_end().to_owned()))
}

/// Removes every `.keep` file whose message `ours` accepts.
fn remove_keeps(git: &Git<'_>, ours: impl Fn(&str) -> bool) -> Result<(), ContentError> {
    let listing = match std::fs::read_dir(pack_directory(git)?) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(ContentError::io("list the packs")(error)),
    };
    for entry in listing {
        let file = entry.map_err(ContentError::io("list the packs"))?.path();
        if file.extension().is_none_or(|extension| extension != "keep") {
            continue;
        }
        if held_message(&file)?.is_some_and(|held| ours(&held)) {
            std::fs::remove_file(&file).map_err(ContentError::io("remove a keep file"))?;
        }
    }
    Ok(())
}
