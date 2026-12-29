//! `session.diff` of a sandboxed session: the trees of its result repository,
//! in two labelled parts, the commits and the uncommitted changes, as `sandbox
//! take` writes the first alone or both.
//!
//! There is no working tree, and neither attributes, an external diff nor a
//! text conversion take part: the guest wrote what is compared, so nothing in
//! it may say how it is shown.

// Rust guideline compliant 2026-12-23

use std::io::{self, BufRead, Read as _};
use std::path::{Path, PathBuf};
use std::process::Output;

use protocol::{
    quoted_guest_name, ProtocolError, RuntimeState, SandboxDiffState, SessionDiffResult, SessionId,
    SessionSandbox, MAX_SESSION_DIFF_BYTES,
};

use super::super::diff::{session_diff_base_unresolved, DIFF_OUTPUT_FLAGS};
use super::super::{runtime_error, session_not_found, SessionRegistry};
use super::not_startable;
use super::repository::owner_output;
use super::repository::{shell_word, ResultRepository, OUTSIDE_NOTE, UNFOLLOWED_NOTE};
use super::results::missing;
use crate::sandbox_host::limit_result_git;
use crate::worktree::{run_output_bounded, GitScope, RepoHookLayer, GIT_COMMAND_TIMEOUT};

/// Most files that did not fit which the note names.
const NAMED_LEFT_OUT: usize = 20;
/// Most JSON-escaped bytes the `not shown for its size` note lines may take.
/// Leaves ample headroom beside [`MAX_SESSION_DIFF_BYTES`] (512 KiB) inside
/// [`protocol::MAX_CONTROL_LINE_BYTES`] (1 MiB) for the envelope and other
/// notes.
const MAX_LEFT_OUT_NOTE_BYTES: usize = 64 * 1024;
/// Most raw bytes of a path that a diff note spells out in full (and offers a
/// `git diff` command for); longer paths are shortened without a command so a
/// few huge paths cannot push the response past the control line limit.
const MAX_FULL_PATH_BYTES: usize = 512;
/// Bytes kept from the start and end of a path shortened in the diff note,
/// matching `sandbox.take`.
const SHORT_HEAD_BYTES: usize = 32;
const SHORT_TAIL_BYTES: usize = 64;
/// Digits of a commit id a label shows.
const SHORT_ID: usize = 12;
/// What starts the diff of each file.
const FILE_HEADER: &[u8] = b"diff --git ";

impl SessionRegistry {
    /// What came out of the sandbox of `id`, compared with the commit the
    /// session started from, or with where it forked off `base`, a name the
    /// repository of the host knows.
    ///
    /// # Errors
    ///
    /// Returns `session_diff_base_unresolved` for a `base` that neither the
    /// host repository nor the result shares a history with, and
    /// `session_diff_failed` when git cannot compare the trees.
    pub(in crate::session) async fn sandbox_diff(
        &self,
        id: &SessionId,
        repository: Option<PathBuf>,
        base: Option<String>,
    ) -> Result<SessionDiffResult, ProtocolError> {
        let stale = self.refresh_result(id).await;
        let host = self.sandbox_host().ok_or_else(not_startable)?;
        // No import moves or prunes what is read below.
        let _results = host.hold_results(&id.0).await;
        let (sandbox, live) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            let live = entry.info.runtime.as_ref().is_some_and(|runtime| {
                !matches!(runtime.state, RuntimeState::Lost | RuntimeState::Terminal)
            });
            (entry.info.sandbox.clone().ok_or_else(not_startable)?, live)
        };
        let shown = base.clone().unwrap_or_else(|| sandbox.base_commit.clone());
        let mut note = note(&sandbox, live, stale);
        let state_shown = sandbox.result.as_ref().map(|result| SandboxDiffState {
            commit: result.commit.clone(),
            snapshot: result.snapshot.clone(),
        });
        let Some(result) = sandbox.result.clone() else {
            return Ok(SessionDiffResult {
                diff: String::new(),
                base: shown,
                truncated: false,
                note: (!note.is_empty()).then(|| note.join("\n")),
                sandbox: Some(SandboxDiffState::default()),
            });
        };
        let search_path = self.refreshed_search_path().await;
        let results = ResultRepository {
            git: crate::git::executable(&search_path)
                .map_err(|message| runtime_error("git_failed", message))?,
            directory: host.result_repository(&id.0),
        };
        let base_commit = sandbox.base_commit.clone();
        let scope = GitScope::new(RepoHookLayer::Skip, &search_path);
        let shown_state = state_shown.clone();
        let session = id.0.clone();
        let compared = tokio::task::spawn_blocking(move || {
            let from = match (base, &repository) {
                (Some(base), Some(repository)) => {
                    fork_point(&results, &scope, repository, &base, &result.commit)?
                }
                (Some(base), None) => return Err(session_diff_base_unresolved(&base, "")),
                (None, _) => base_commit,
            };
            let mut compared = parts(&results, &from, &result.commit, result.snapshot.as_deref())?;
            // The command names where the branch stands. Only files that run
            // by themselves need it, and the diff does not depend on the
            // owner's repository otherwise.
            if let (true, Some(repository), Some(shown)) =
                (compared.flagged, &repository, &shown_state)
            {
                compared.pin = branch_at(repository, &scope, &sandbox.branch).map(|branch_at| {
                    format!(
                        "to take what is shown here: `pohunek sandbox take {session} --expect \
                         {}:{}:{branch_at} --accept-auto-run-files`, with `--uncommitted` for both \
                         parts",
                        shown.commit,
                        shown.snapshot.as_deref().unwrap_or_default(),
                    )
                });
            }
            Ok(compared)
        })
        .await
        .map_err(|error| failed(format!("the diff task panicked: {error}")))??;
        note.extend(compared.left_out);
        note.extend(compared.pin);
        Ok(SessionDiffResult {
            diff: compared.diff,
            base: shown,
            truncated: compared.truncated,
            note: (!note.is_empty()).then(|| note.join("\n")),
            sandbox: state_shown,
        })
    }
}

/// Where `branch` of the owner's repository stands, empty when there is none,
/// and `None` when the repository does not say.
fn branch_at(repository: &Path, scope: &GitScope, branch: &str) -> Option<String> {
    let name = format!("refs/heads/{branch}");
    let output = owner_output(
        repository,
        scope,
        &["rev-parse", "--verify", "--quiet", &name],
    )
    .ok()?;
    match output.status.code() {
        Some(0) => Some(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        Some(1) => Some(String::new()),
        _ => None,
    }
}

fn failed(detail: String) -> ProtocolError {
    runtime_error("session_diff_failed", detail)
}

/// The commit where `tip` forked off `base`: the host repository names the
/// commit, and the result repository holds the history of the session.
fn fork_point(
    results: &ResultRepository,
    scope: &GitScope,
    repository: &Path,
    base: &str,
    tip: &str,
) -> Result<String, ProtocolError> {
    let unresolved = |output: &Output| {
        session_diff_base_unresolved(base, &String::from_utf8_lossy(&output.stderr))
    };
    let commit = format!("{base}^{{commit}}");
    let named = owner_output(
        repository,
        scope,
        &["rev-parse", "--verify", "--end-of-options", &commit],
    )?;
    if !named.status.success() {
        return Err(unresolved(&named));
    }
    let named = String::from_utf8_lossy(&named.stdout).trim().to_owned();
    // A commit made on the host after the seed is only in the host's objects.
    let objects = owner_output(
        repository,
        scope,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    if !objects.status.success() {
        return Err(unresolved(&objects));
    }
    let objects = String::from_utf8_lossy(&objects.stdout);
    let quoted = objects
        .trim_end_matches('\n')
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let mut command = crate::git::command_of(&results.git);
    limit_result_git(&mut command);
    command
        .arg("--git-dir")
        .arg(&results.directory)
        .args(["merge-base", &named, tip])
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", format!("\"{quoted}\""));
    let merged = run_output_bounded(command, GIT_COMMAND_TIMEOUT).map_err(failed)?;
    if !merged.status.success() {
        return Err(unresolved(&merged));
    }
    Ok(String::from_utf8_lossy(&merged.stdout).trim().to_owned())
}

/// One of the two parts: what lies between two trees.
struct Part {
    label: String,
    files: Vec<File>,
}

/// The diff of one file.
struct File {
    path: Vec<u8>,
    /// Something runs or follows it by itself.
    first: bool,
    /// Its text, unless it alone is above the budget.
    text: Option<String>,
    shown: bool,
    from: String,
    to: String,
}

struct Compared {
    diff: String,
    /// Some file of it runs by itself.
    flagged: bool,
    truncated: bool,
    left_out: Vec<String>,
    /// The command that takes what is shown.
    pin: Option<String>,
}

/// The commits from `from` to `commit` and the uncommitted changes of
/// `snapshot`, within the size of a diff. Files that run by themselves take
/// their room first, and one that does not fit costs no other its place.
fn parts(
    results: &ResultRepository,
    from: &str,
    commit: &str,
    snapshot: Option<&str>,
) -> Result<Compared, ProtocolError> {
    let short = |id: &str| id.get(..SHORT_ID).unwrap_or(id).to_owned();
    let mut parts = Vec::new();
    let (files, mut unexamined) = files(results, from, commit).map_err(failed)?;
    let committed = !files.is_empty();
    let label = if committed {
        format!(
            "# Committed changes, {}..{}: `sandbox take` writes these.\n",
            short(from),
            short(commit)
        )
    } else {
        "# Committed changes: none.\n".to_owned()
    };
    parts.push(Part { label, files });
    if let Some(snapshot) = snapshot {
        let (files, unfollowed) = self::files(results, commit, snapshot).map_err(failed)?;
        unexamined.incomplete |= unfollowed.incomplete;
        unexamined.outside |= unfollowed.outside;
        if !files.is_empty() {
            parts.push(Part {
                label: format!(
                    "# Uncommitted changes, {}..{}: only `sandbox take --uncommitted` writes these.\n",
                    short(commit),
                    short(snapshot)
                ),
                files,
            });
        }
    }
    if parts.iter().all(|part| part.files.is_empty()) {
        return Ok(Compared {
            diff: String::new(),
            flagged: false,
            truncated: false,
            left_out: Vec::new(),
            pin: None,
        });
    }
    let mut compared = fitted(results, parts);
    if unexamined.incomplete {
        compared.left_out.push(UNFOLLOWED_NOTE.to_owned());
    }
    if unexamined.outside {
        compared.left_out.push(OUTSIDE_NOTE.to_owned());
    }
    Ok(compared)
}

fn fitted(results: &ResultRepository, mut parts: Vec<Part>) -> Compared {
    let mut used: usize = parts.iter().map(|part| escaped_len(&part.label)).sum();
    for first in [true, false] {
        for file in parts.iter_mut().flat_map(|part| &mut part.files) {
            if file.first != first {
                continue;
            }
            let Some(text) = &file.text else {
                continue;
            };
            let length = escaped_len(text);
            if used.saturating_add(length) <= MAX_SESSION_DIFF_BYTES {
                used += length;
                file.shown = true;
            }
        }
    }
    let flagged = parts
        .iter()
        .flat_map(|part| &part.files)
        .any(|file| file.first);
    let mut diff = String::new();
    let mut omitted = Vec::new();
    for part in &mut parts {
        diff.push_str(&part.label);
        part.files.sort_by_key(|file| !file.first);
        for file in &part.files {
            match &file.text {
                Some(text) if file.shown => diff.push_str(text),
                _ => omitted.push(file),
            }
        }
    }
    let truncated = !omitted.is_empty();
    omitted.sort_by_key(|file| !file.first);
    let directory = shell_word(&results.directory.to_string_lossy());
    let mut left_out: Vec<String> = Vec::new();
    let mut note_bytes: usize = 0;
    for file in omitted.iter().take(NAMED_LEFT_OUT) {
        let mut line = left_out_line(&directory, file);
        // Reserve 2 bytes for the JSON-escaped `\n` separator when joined.
        let mut cost = escaped_len(&line).saturating_add(2);
        // If a single line alone exceeds the budget (for example due to an
        // unusually long result directory path), drop its command and shorten
        // its path.
        if cost > MAX_LEFT_OUT_NOTE_BYTES {
            line = format!("not shown for its size: `{}`", short_guest_name(&file.path));
            cost = escaped_len(&line).saturating_add(2);
        }
        if !left_out.is_empty() && note_bytes.saturating_add(cost) > MAX_LEFT_OUT_NOTE_BYTES {
            break;
        }
        note_bytes = note_bytes.saturating_add(cost);
        left_out.push(line);
    }
    let unnamed = omitted.len().saturating_sub(left_out.len());
    if unnamed > 0 {
        left_out.push(format!("and {unnamed} more files not shown for their size"));
    }
    Compared {
        diff,
        flagged,
        truncated,
        left_out,
        pin: None,
    }
}

/// What of the links of a list of changes was not examined.
struct Unexamined {
    /// Not every link was followed.
    incomplete: bool,
    /// A link leads out of the repository or cannot be followed.
    outside: bool,
}

/// The diffs of the files between `from` and `to`, each with its path.
fn files(
    results: &ResultRepository,
    from: &str,
    to: &str,
) -> Result<(Vec<File>, Unexamined), String> {
    let changes = results.changes(from, to)?;
    let flagged = results.auto_run(&changes, to)?;
    let mut args = vec!["diff"];
    args.extend(DIFF_OUTPUT_FLAGS);
    // Without renames, the files come as `changes` lists them.
    args.extend(["--no-textconv", "--submodule=short", "--no-renames"]);
    // The owner's choices for what a diff hides and in which order would set
    // the texts apart from the listed files.
    args.extend(["--ignore-submodules=none", "-O/dev/null"]);
    args.extend(["--end-of-options", from, to, "--"]);
    let unexamined = Unexamined {
        incomplete: flagged.incomplete,
        outside: !flagged.outside.is_empty(),
    };
    let flagged: std::collections::HashSet<Vec<u8>> = flagged.paths.into_iter().collect();
    let first: Vec<bool> = changes
        .iter()
        .map(|change| flagged.contains(&change.path))
        .collect();
    let texts = results.stream(&args, |output| split(output, &first))?;
    if texts.len() != changes.len() {
        return Err("git compared other files than it listed".to_owned());
    }
    let files = changes
        .into_iter()
        .zip(texts)
        .zip(first)
        .map(|((change, text), first)| File {
            first,
            path: change.path,
            text,
            shown: false,
            from: from.to_owned(),
            to: to.to_owned(),
        })
        .collect();
    Ok((files, unexamined))
}

/// The output of `git diff` cut into the diffs of its files, the one at an
/// index of `first` marked as running by itself. A guest can name one large
/// file at any number of paths, so no more is held than could be shown: one
/// budget of a diff for the marked files and one for the others. A file beyond
/// it is `None`.
fn split(output: &mut dyn BufRead, first: &[bool]) -> io::Result<Vec<Option<String>>> {
    let mut files = Vec::new();
    let mut held = [0_usize; 2];
    let mut current: Option<Vec<u8>> = None;
    let mut header = Vec::new();
    let mut line = Vec::new();
    let mut at_start = true;
    let mut close = |files: &mut Vec<Option<String>>, text: Option<Vec<u8>>| {
        let class = usize::from(first.get(files.len()).copied().unwrap_or_default());
        files.push(text.and_then(|text| {
            let text = String::from_utf8_lossy(&text).into_owned();
            let total = held[class].saturating_add(escaped_len(&text));
            (total <= MAX_SESSION_DIFF_BYTES).then(|| {
                held[class] = total;
                text
            })
        }));
    };
    let mut open = false;
    loop {
        line.clear();
        let limit = u64::try_from(MAX_SESSION_DIFF_BYTES).unwrap_or(u64::MAX);
        let read = (&mut *output).take(limit).read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        // A file that changes its type comes as two diffs under one header.
        if at_start && line.starts_with(FILE_HEADER) && line != header {
            header.clone_from(&line);
            if open {
                close(&mut files, current.take());
            }
            open = true;
            current = Some(Vec::new());
        }
        at_start = line.ends_with(b"\n");
        if let Some(text) = &mut current {
            if text.len() + line.len() > MAX_SESSION_DIFF_BYTES {
                current = None;
            } else {
                text.extend_from_slice(&line);
            }
        }
    }
    if open {
        close(&mut files, current);
    }
    Ok(files)
}

/// Formats one `not shown for its size` note line, shortening paths longer
/// than [`MAX_FULL_PATH_BYTES`] and omitting the command when the path is
/// shortened or not shell-safe.
fn left_out_line(directory: &str, file: &File) -> String {
    if file.path.len() > MAX_FULL_PATH_BYTES {
        return format!("not shown for its size: `{}`", short_guest_name(&file.path));
    }
    // Only a name that a shell takes unchanged makes a command.
    let name = quoted_guest_name(&file.path);
    let command = match std::str::from_utf8(&file.path) {
        Ok(path) if name == path => format!(
            "; read it on the daemon's computer with `git --no-pager --git-dir {directory} diff \
             --no-ext-diff --no-textconv {} {} -- {} | cat -v`",
            file.from,
            file.to,
            shell_word(path)
        ),
        _ => String::new(),
    };
    format!("not shown for its size: `{name}`{command}")
}

/// `path` with its middle replaced by a byte count marker, matching
/// `sandbox.take`.
fn short_guest_name(path: &[u8]) -> String {
    let Some(cut) = path
        .len()
        .checked_sub(SHORT_HEAD_BYTES + SHORT_TAIL_BYTES)
        .filter(|cut| *cut > 0)
    else {
        return quoted_guest_name(path);
    };
    format!(
        "{}[... {cut} bytes shortened ...]{}",
        quoted_guest_name(&path[..SHORT_HEAD_BYTES]),
        quoted_guest_name(&path[path.len() - SHORT_TAIL_BYTES..])
    )
}

/// The bytes `text` takes as a JSON string.
fn escaped_len(text: &str) -> usize {
    // A `&str` always serializes, between two quotes.
    serde_json::to_string(text).map_or(usize::MAX, |json| json.len() - 2)
}

/// What the diff of `sandbox` does not show, or why it may be old.
fn note(sandbox: &SessionSandbox, live: bool, stale: Option<String>) -> Vec<String> {
    let old = stale.is_some();
    let mut lines: Vec<String> = stale.into_iter().collect();
    let Some(result) = &sandbox.result else {
        lines.push("nothing has come out of the sandbox yet".to_owned());
        return lines;
    };
    if old {
        lines.push(format!("shown is what came out at {}", result.exported_at));
    }
    lines.extend(missing(result));
    // A running session's disk is always ahead of its export.
    if lines.is_empty() && !live && !sandbox.fully_exported {
        lines.push(
            "not everything on the session's disk came out, for example another branch or a stash"
                .to_owned(),
        );
    }
    lines
}
