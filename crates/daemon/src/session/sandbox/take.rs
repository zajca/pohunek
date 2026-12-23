//! `sandbox.take`: moving what came out of a sandbox into a branch of the
//! owner's repository.
//!
//! The guest wrote the trees, so the comparison runs in the session's result
//! repository without attributes, and the one command that writes to the
//! owner's repository runs with every hook off.

// Rust guideline compliant 2026-12-23

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use protocol::{
    quoted_guest_name, ErrorClass, ProtocolError, SandboxName, SandboxNames, SandboxResult,
    SandboxSnapshotState, SandboxTakeOutcome, SandboxTakeParams, SandboxTakeResult,
    SandboxTakeState, SandboxTaken, SessionSandbox, MAX_SANDBOX_TAKE_NAMES,
    SANDBOX_BRANCH_CHECKED_OUT_CODE, SANDBOX_BRANCH_DIVERGED_CODE, SANDBOX_RESULT_CHANGED_CODE,
    SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE,
};

use super::super::diff::git_output;
use super::super::{runtime_error, session_not_found, SessionRegistry};
use super::not_startable;
use crate::sandbox_host::{RESULT_REF, SNAPSHOT_REF};
use crate::worktree::{
    git_command, run_output_bounded, validate_git_ref_arg, GitScope, RepoHookLayer,
    GIT_COMMAND_TIMEOUT,
};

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
    "claude.md",
    "claude.local.md",
    "gemini.md",
    "opencode.json",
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

/// Longest the fetch into the owner's repository takes: an export may carry
/// hundreds of megabytes.
const FETCH_TIMEOUT: Duration = Duration::from_mins(10);
/// Most changed symlinks whose targets are read; further ones are listed
/// unread.
const MAX_LINKS_READ: usize = 256;

const COMMIT_POINTER_MODE: &str = "160000";
const SYMLINK_MODE: &str = "120000";

/// What one take reads and writes.
struct Take {
    git: PathBuf,
    scope: GitScope,
    repository: PathBuf,
    results: PathBuf,
    branch: String,
    sandbox: SessionSandbox,
}

impl SessionRegistry {
    /// Creates or fast-forwards a branch with what came out of the sandbox of
    /// the session, or says what that would do.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_branch_checked_out`, `sandbox_branch_diverged`,
    /// `sandbox_take_needs_confirmation`, `sandbox_result_changed`, and the
    /// errors of the import and of git.
    pub async fn sandbox_take(
        &self,
        params: SandboxTakeParams,
    ) -> Result<SandboxTakeResult, ProtocolError> {
        let id = params.session_id.clone();
        if let Some(branch) = params.branch.as_deref() {
            validate_git_ref_arg(branch, "branch")?;
        }
        // A take that confirms a preview writes what was shown and asks for
        // nothing newer.
        let stale = if params.expected.is_none() {
            self.refresh_result(&id).await
        } else {
            None
        };
        // Held to the end: no run may replace the result while it is written.
        let _guard = self.lock_lifecycle(&id).await;
        self.import_result(&id).await?;
        let (sandbox, repository) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(&id).ok_or_else(|| session_not_found(&id.0))?;
            let sandbox = entry.info.sandbox.as_deref().cloned().ok_or_else(|| {
                runtime_error(
                    "session_not_sandboxed",
                    format!("session {} has no sandbox to take work from", id.0),
                )
            })?;
            (sandbox, entry.info.repo.clone())
        };
        let branch = params
            .branch
            .clone()
            .unwrap_or_else(|| sandbox.branch.clone());
        let Some(repository) = repository else {
            return Err(runtime_error(
                "session_no_worktree",
                format!("session {} names no repository", id.0),
            ));
        };
        let host = self.sandbox_host().ok_or_else(not_startable)?;
        let search_path = self.refreshed_search_path().await;
        let take = Take {
            git: crate::git::executable(&search_path)
                .map_err(|message| runtime_error("git_failed", message))?,
            scope: GitScope::new(RepoHookLayer::Skip, &search_path),
            repository,
            results: host.result_repository(&id.0),
            branch,
            sandbox,
        };
        let (mut result, taken) = tokio::task::spawn_blocking(move || take.run(&params))
            .await
            .map_err(|error| failed(format!("the task panicked: {error}")))??;
        if let Some(taken) = taken {
            self.record_taken(&id, taken).await?;
        }
        result.notes.extend(stale);
        Ok(result)
    }
}

impl Take {
    /// The answer, and what to record as taken.
    fn run(
        &self,
        params: &SandboxTakeParams,
    ) -> Result<(SandboxTakeResult, Option<SandboxTaken>), ProtocolError> {
        let format = self.owner(&["check-ref-format", &self.full_branch()])?;
        if !format.status.success() {
            return Err(ProtocolError::new(
                ErrorClass::Runtime,
                "invalid_branch",
                format!("{:?} is no branch name", self.branch),
                Some("give another name with `--branch`".to_owned()),
            ));
        }
        let mut answer = SandboxTakeResult {
            outcome: SandboxTakeOutcome::Nothing,
            branch: self.branch.clone(),
            state: None,
            tip: None,
            commits: 0,
            uncommitted: SandboxNames::default(),
            auto_run: SandboxNames::default(),
            auto_run_uncommitted: SandboxNames::default(),
            notes: self.notes(),
        };
        let Some(result) = &self.sandbox.result else {
            answer
                .notes
                .push("nothing has come out of the sandbox yet".to_owned());
            return Ok((answer, None));
        };
        let base = &self.sandbox.base_commit;
        let branch_at = self.branch_at()?;
        let state = SandboxTakeState {
            commit: result.commit.clone(),
            snapshot: result.snapshot.clone(),
            branch_at: branch_at.clone(),
        };
        self.describe(base, result, &mut answer)?;
        answer.state = Some(state.clone());

        let included = if params.uncommitted {
            result.snapshot.clone()
        } else {
            None
        };
        let tip = included.clone().unwrap_or_else(|| result.commit.clone());
        let take_record = SandboxTaken {
            commit: result.commit.clone(),
            snapshot: included.clone(),
        };
        // A preview offers the uncommitted files even when there is no commit.
        let offers = params.preview && result.snapshot.is_some();
        if tip == *base && !offers {
            return Ok((answer, None));
        }
        answer.tip = Some(tip.clone());

        // The branch holds the commits already, alone or with the uncommitted
        // files an earlier take added.
        let earlier = self.sandbox.taken.as_ref().filter(|taken| {
            !params.uncommitted
                && taken.commit == result.commit
                && taken.snapshot.is_some()
                && taken.snapshot == branch_at
        });
        let offers_more = params.preview && earlier.is_none() && self.untaken(result);
        if (branch_at.as_deref() == Some(tip.as_str()) && !offers_more) || earlier.is_some() {
            answer.outcome = SandboxTakeOutcome::AlreadyTaken;
            answer.tip = branch_at;
            let record = (!params.preview && earlier.is_none()).then_some(take_record);
            return Ok((answer, record));
        }
        self.require_writable(branch_at.as_deref(), &tip)?;
        if params.preview {
            answer.outcome = SandboxTakeOutcome::Preview;
            return Ok((answer, None));
        }
        if params
            .expected
            .as_ref()
            .is_some_and(|expected| *expected != state)
        {
            return Err(ProtocolError::new(
                ErrorClass::Runtime,
                SANDBOX_RESULT_CHANGED_CODE,
                "the session's work or the branch changed after it was shown",
                Some("run `pohunek sandbox take` again".to_owned()),
            ));
        }
        let flagged = if included.is_some() {
            &answer.auto_run_uncommitted
        } else {
            &answer.auto_run
        };
        if flagged.total() > 0 && !params.accept_auto_run_files {
            return Err(needs_confirmation(flagged));
        }
        self.write(included.is_some())?;
        answer.outcome = if branch_at.is_some() {
            SandboxTakeOutcome::FastForwarded
        } else {
            SandboxTakeOutcome::Created
        };
        Ok((answer, Some(take_record)))
    }

    /// Fills in what came out: the counts and the files to be decided on.
    fn describe(
        &self,
        base: &str,
        result: &SandboxResult,
        answer: &mut SandboxTakeResult,
    ) -> Result<(), ProtocolError> {
        answer.commits = self.commits(base, &result.commit)?;
        answer.auto_run = self.auto_run(base, &result.commit)?;
        answer.auto_run_uncommitted = match &result.snapshot {
            Some(snapshot) => self.auto_run(base, snapshot)?,
            None => answer.auto_run.clone(),
        };
        if let Some(snapshot) = &result.snapshot {
            answer.uncommitted = names(
                self.changes(&result.commit, snapshot)?
                    .iter()
                    .map(|change| change.path.as_slice()),
            );
        }
        Ok(())
    }

    /// Refuses a branch that is in use, or holds what `tip` does not build on.
    fn require_writable(&self, branch_at: Option<&str>, tip: &str) -> Result<(), ProtocolError> {
        if self.checked_out()? {
            return Err(ProtocolError::new(
                ErrorClass::Runtime,
                SANDBOX_BRANCH_CHECKED_OUT_CODE,
                format!("branch {:?} is checked out in a worktree", self.branch),
                Some("give another branch with `--branch`".to_owned()),
            ));
        }
        match branch_at {
            Some(at) if !self.is_ancestor(at, tip)? => Err(self.diverged(at)),
            _ => Ok(()),
        }
    }

    /// Whether `result` has uncommitted files that no take has had: a person
    /// is still to be offered them, although the branch holds the commits.
    fn untaken(&self, result: &SandboxResult) -> bool {
        result.snapshot.is_some()
            && self
                .sandbox
                .taken
                .as_ref()
                .is_none_or(|taken| taken.snapshot != result.snapshot)
    }

    fn full_branch(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }

    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        let Some(result) = &self.sandbox.result else {
            return notes;
        };
        if result.snapshot_state == SandboxSnapshotState::Failed {
            notes.push(format!(
                "uncommitted changes are missing: {}",
                result
                    .snapshot_failure
                    .as_deref()
                    .unwrap_or("no reason given")
            ));
        }
        notes.extend(
            result
                .left_out
                .iter()
                .map(|name| format!("left out: `{name}` has its own repository")),
        );
        if result.left_out_omitted > 0 {
            notes.push(format!("and {} more folders", result.left_out_omitted));
        }
        if notes.is_empty() && !self.sandbox.fully_exported {
            notes.push("not everything on the session's disk came out".to_owned());
        }
        notes
    }

    fn owner(&self, args: &[&str]) -> Result<Output, ProtocolError> {
        git_output(&self.repository, &self.scope, args)
    }

    /// git in the result repository, where nothing the guest wrote says how a
    /// tree is read.
    fn result_git(&self, args: &[&str]) -> Result<Output, ProtocolError> {
        let mut command = crate::git::command_of(&self.git);
        command
            .arg("--git-dir")
            .arg(&self.results)
            .args(["-c", "core.attributesFile=/dev/null"])
            .args(args)
            .env("GIT_ATTR_NOSYSTEM", "1");
        run_output_bounded(command, GIT_COMMAND_TIMEOUT).map_err(failed)
    }

    /// [`Self::result_git`] that has to succeed: a list that is cut or missing
    /// says nothing about what it would hold.
    fn read_result(&self, args: &[&str]) -> Result<Vec<u8>, ProtocolError> {
        let output = self.result_git(args)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(git_failure(&output))
        }
    }

    fn branch_at(&self) -> Result<Option<String>, ProtocolError> {
        let output = self.owner(&["rev-parse", "--verify", "--quiet", &self.full_branch()])?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => Err(git_failure(&output)),
        }
    }

    fn checked_out(&self) -> Result<bool, ProtocolError> {
        let output = self.owner(&["worktree", "list", "--porcelain", "-z"])?;
        if !output.status.success() {
            return Err(git_failure(&output));
        }
        let line = format!("branch {}", self.full_branch());
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .any(|field| field == line.as_bytes()))
    }

    /// Whether `tip` builds on `commit`. A commit the result repository lacks
    /// is one it does not build on.
    fn is_ancestor(&self, commit: &str, tip: &str) -> Result<bool, ProtocolError> {
        let present = self.result_git(&["cat-file", "-e", &format!("{commit}^{{commit}}")])?;
        if !present.status.success() {
            return Ok(false);
        }
        let output = self.result_git(&["merge-base", "--is-ancestor", commit, tip])?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(git_failure(&output)),
        }
    }

    fn diverged(&self, at: &str) -> ProtocolError {
        let earlier = self
            .sandbox
            .taken
            .as_ref()
            .is_some_and(|taken| taken.snapshot.as_deref() == Some(at));
        let what = if earlier {
            format!(
                "branch {:?} holds the uncommitted files of an earlier take as a commit of \
                 its own, which the session does not build on",
                self.branch
            )
        } else {
            format!(
                "branch {:?} has commits the session's work does not build on",
                self.branch
            )
        };
        ProtocolError::new(
            ErrorClass::Runtime,
            SANDBOX_BRANCH_DIVERGED_CODE,
            what,
            Some("give another branch with `--branch`".to_owned()),
        )
    }

    fn commits(&self, base: &str, commit: &str) -> Result<u32, ProtocolError> {
        let range = format!("{base}..{commit}");
        let count = self.read_result(&["rev-list", "--count", &range, "--"])?;
        String::from_utf8_lossy(&count)
            .trim()
            .parse()
            .map_err(|_error| failed("git counted no number".to_owned()))
    }

    /// The files that differ between two trees. A rename is a removal and an
    /// addition, so a file moved somewhere is seen where it lands.
    fn changes(&self, from: &str, to: &str) -> Result<Vec<Change>, ProtocolError> {
        let raw = self.read_result(&[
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
        ])?;
        parse_changes(&raw).ok_or_else(|| failed("git listed the changes unreadably".to_owned()))
    }

    /// The changed files of `to` that something runs or follows by itself.
    fn auto_run(&self, base: &str, to: &str) -> Result<SandboxNames, ProtocolError> {
        let mut flagged = Vec::new();
        let mut links_read = 0;
        for change in self.changes(base, to)? {
            let listed = change.path.split(|byte| *byte == b'/').any(|component| {
                AUTO_RUN_NAMES
                    .iter()
                    .any(|name| component.eq_ignore_ascii_case(name.as_bytes()))
            });
            let pointer =
                change.old_mode == COMMIT_POINTER_MODE || change.new_mode == COMMIT_POINTER_MODE;
            let leaves = !listed && !pointer && change.new_mode == SYMLINK_MODE && {
                links_read += 1;
                links_read > MAX_LINKS_READ || {
                    let target = self.read_result(&["cat-file", "blob", &change.new_id])?;
                    leaves_tree(&change.path, &target)
                }
            };
            if listed || pointer || leaves {
                flagged.push(change.path);
            }
        }
        Ok(names(flagged.iter().map(Vec::as_slice)))
    }

    /// Fetches the result or the snapshot into the branch. git itself refuses
    /// an update that is no fast-forward and a branch that is in use.
    fn write(&self, snapshot: bool) -> Result<(), ProtocolError> {
        let source = if snapshot { SNAPSHOT_REF } else { RESULT_REF };
        let refspec = format!("{source}:{}", self.full_branch());
        let results = self
            .results
            .to_str()
            .ok_or_else(|| failed("the result repository's path is not UTF-8".to_owned()))?;
        let mut command = git_command(&self.repository, &self.scope).map_err(failed)?;
        command.args([
            "-c",
            "transfer.fsckObjects=true",
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "fetch.writeCommitGraph=false",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--end-of-options",
            results,
            &refspec,
        ]);
        let output = run_output_bounded(command, FETCH_TIMEOUT).map_err(failed)?;
        if output.status.success() {
            Ok(())
        } else {
            Err(git_failure(&output))
        }
    }
}

struct Change {
    old_mode: String,
    new_mode: String,
    new_id: String,
    path: Vec<u8>,
}

/// The records of `diff-tree -r -z`: `:old new oid oid status`, NUL, path, NUL.
fn parse_changes(raw: &[u8]) -> Option<Vec<Change>> {
    let mut fields = raw.split(|byte| *byte == 0);
    let mut changes = Vec::new();
    while let Some(header) = fields.next().filter(|header| !header.is_empty()) {
        let header = std::str::from_utf8(header).ok()?.strip_prefix(':')?;
        let mut parts = header.split(' ');
        let old_mode = parts.next()?.to_owned();
        let new_mode = parts.next()?.to_owned();
        let _old_id = parts.next()?;
        let new_id = parts.next()?.to_owned();
        changes.push(Change {
            old_mode,
            new_mode,
            new_id,
            path: fields.next()?.to_vec(),
        });
    }
    Some(changes)
}

/// Whether the symlink at `path` pointing to `target` may lead out of the
/// tree. A `..` after a name is one too: that name may itself be a link.
fn leaves_tree(path: &[u8], target: &[u8]) -> bool {
    if target.starts_with(b"/") {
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

fn names<'a>(paths: impl Iterator<Item = &'a [u8]>) -> SandboxNames {
    let mut listed = SandboxNames::default();
    for path in paths {
        if listed.names.len() < MAX_SANDBOX_TAKE_NAMES {
            listed.names.push(SandboxName {
                name: quoted_guest_name(path),
                bytes: hex(path),
            });
        } else {
            listed.omitted = listed.omitted.saturating_add(1);
        }
    }
    listed
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        // Writing into a `String` cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn needs_confirmation(flagged: &SandboxNames) -> ProtocolError {
    let mut listed = flagged
        .names
        .iter()
        .map(|name| format!("`{}`", name.name))
        .collect::<Vec<_>>()
        .join(", ");
    let more = flagged.total() - flagged.names.len() as u64;
    if more > 0 {
        listed = format!("{listed} and {more} more");
    }
    ProtocolError::new(
        ErrorClass::Runtime,
        SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE,
        format!("the change holds files that tools run by themselves: {listed}"),
        Some("read them with `session diff`, then add `--accept-auto-run-files`".to_owned()),
    )
}

fn failed(detail: String) -> ProtocolError {
    runtime_error("sandbox_take_failed", detail)
}

fn git_failure(output: &Output) -> ProtocolError {
    failed(
        String::from_utf8_lossy(&output.stderr)
            .trim()
            .escape_debug()
            .to_string(),
    )
}
