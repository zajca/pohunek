//! `sandbox.take`: moving what came out of a sandbox into a branch of the
//! owner's repository.
//!
//! The guest wrote the trees, so the comparison runs in the session's result
//! repository without attributes, and the one command that writes to the
//! owner's repository runs with every hook off.

// Rust guideline compliant 2026-12-23

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use protocol::RuntimeState;
use protocol::{
    quoted_guest_name, ErrorClass, ProtocolError, SandboxName, SandboxNames, SandboxResult,
    SandboxSnapshotState, SandboxTakeOutcome, SandboxTakeParams, SandboxTakeResult,
    SandboxTakeState, SandboxTaken, SessionId, SessionSandbox, MAX_CONTROL_LINE_BYTES,
    MAX_SANDBOX_TAKE_NAMES, SANDBOX_BRANCH_CHECKED_OUT_CODE, SANDBOX_BRANCH_DIVERGED_CODE,
    SANDBOX_IMPORT_REFUSED_CODE, SANDBOX_RESULT_CHANGED_CODE, SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE,
};

use super::super::{runtime_error, session_not_found, SessionRegistry};
use super::not_startable;
use super::refuse_head_as_branch;
use super::repository::{owner_command, owner_input, owner_output};
use super::repository::{shell_word, AutoRun, ResultRepository, OUTSIDE_NOTE, UNFOLLOWED_NOTE};
use super::results::missing;
use crate::sandbox_host::{limit_result_git, RESULT_REF, SNAPSHOT_REF};
use crate::worktree::{run_output_bounded, validate_git_ref_arg, GitScope, RepoHookLayer};

/// Longest the fetch into the owner's repository takes: an export may carry
/// hundreds of megabytes.
const FETCH_TIMEOUT: Duration = Duration::from_mins(10);
/// Most bytes one list of names takes in an answer. Its three lists, or the
/// message of a refusal, stay within one line of the protocol.
const MAX_NAMES_BYTES: usize = MAX_CONTROL_LINE_BYTES / 5;
/// Bytes of the start and of the end of a name that is shown shortened, so
/// that a file is still told apart from its folder. [`MAX_SANDBOX_TAKE_NAMES`]
/// of the longest such forms fit in [`MAX_NAMES_BYTES`].
const SHORT_HEAD_BYTES: usize = 32;
const SHORT_TAIL_BYTES: usize = 64;

/// What one take reads and writes.
struct Take {
    scope: GitScope,
    repository: PathBuf,
    results: ResultRepository,
    session: SessionId,
    branch: String,
    sandbox: SessionSandbox,
    /// Whether the session still has a runtime.
    live: bool,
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
        // A take that confirms what was shown writes that and asks for
        // nothing newer.
        let pinned = params.expected.is_some();
        let mut stale = if pinned {
            None
        } else {
            self.refresh_result(&id).await
        };
        let host = self.sandbox_host().ok_or_else(not_startable)?;
        // Held to the end: no import may move what is checked and written.
        let held = host.hold_results(&id.0).await;
        let mut failed_import = None;
        if !pinned {
            if let Err(error) = self.import_held(&held, &id).await {
                // What came out before can still be taken.
                stale.get_or_insert_with(|| {
                    format!(
                        "the last export is not taken in: {}",
                        error.msg.escape_debug()
                    )
                });
                failed_import = Some(error);
            }
        }
        let (sandbox, repository, live) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(&id).ok_or_else(|| session_not_found(&id.0))?;
            let sandbox = entry.info.sandbox.as_deref().cloned().ok_or_else(|| {
                runtime_error(
                    "session_not_sandboxed",
                    format!("session {} has no sandbox to take work from", id.0),
                )
            })?;
            let live = entry.info.runtime.as_ref().is_some_and(|runtime| {
                !matches!(runtime.state, RuntimeState::Lost | RuntimeState::Terminal)
            });
            (sandbox, entry.info.repo.clone(), live)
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
        if let Some(error) = failed_import.filter(|_error| sandbox.result.is_none()) {
            return Err(error);
        }
        let search_path = self.refreshed_search_path().await;
        let git = crate::git::executable(&search_path)
            .map_err(|message| runtime_error("git_failed", message))?;
        let take = Take {
            scope: GitScope::new(RepoHookLayer::Skip, &search_path),
            repository,
            results: ResultRepository {
                git,
                directory: host.result_repository(&id.0),
            },
            session: id.clone(),
            branch,
            sandbox,
            live,
        };
        let (mut result, taken) = tokio::task::spawn_blocking(move || take.run(&params))
            .await
            .map_err(|error| failed(format!("the task panicked: {error}")))??;
        if let Some(taken) = taken {
            apply_record_taken(&mut result, self.record_taken(&id, taken).await);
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
        refuse_head_as_branch(&self.branch)?;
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
        self.require_work(result)?;
        let behind = self.describe(base, result, branch_at.as_deref(), &mut answer)?;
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
        let replaces_at = self.replaceable(branch_at.as_deref(), &tip)?;
        let offers_more = params.preview && earlier.is_none() && self.untaken(result);
        if (branch_at.as_deref() == Some(tip.as_str()) && !offers_more) || earlier.is_some() {
            answer.outcome = SandboxTakeOutcome::AlreadyTaken;
            answer.tip = branch_at;
            let record = (!params.preview && earlier.is_none()).then_some(take_record);
            return Ok((answer, record));
        }
        self.require_writable(branch_at.as_deref(), &tip, replaces_at.is_some())?;
        if params.preview {
            answer.outcome = SandboxTakeOutcome::Preview;
            return Ok((answer, None));
        }
        if params
            .expected
            .as_ref()
            .is_some_and(|expected| *expected != state)
        {
            return Err(changed());
        }
        let flagged = if included.is_some() {
            &answer.auto_run_uncommitted
        } else {
            &answer.auto_run
        };
        if flagged.total() > 0 && !params.accept_auto_run_files {
            let behind = behind[usize::from(included.is_some())];
            return Err(self.needs_confirmation(flagged, &state, included.is_some(), behind));
        }
        self.write_answer(
            &mut answer,
            &tip,
            included.is_some(),
            replaces_at,
            branch_at.is_some(),
            result,
        )?;
        Ok((answer, Some(take_record)))
    }

    /// Writes `tip` to the branch: replaces the snapshot `replaces_at` names,
    /// or creates or fast-forwards the branch, and fills in the outcome and
    /// what a replacement says.
    fn write_answer(
        &self,
        answer: &mut SandboxTakeResult,
        tip: &str,
        uncommitted: bool,
        replaces_at: Option<String>,
        existed: bool,
        result: &SandboxResult,
    ) -> Result<(), ProtocolError> {
        if let Some(old) = replaces_at {
            self.replace_tip(&old, tip, uncommitted)?;
            answer.outcome = SandboxTakeOutcome::Replaced;
            let mut note =
                format!("the branch held the uncommitted files of an earlier take as `{old}`");
            if result.snapshot.is_some() && !uncommitted {
                note.push_str(
                    "; those uncommitted files are no longer in the branch and `--uncommitted` \
                     brings them",
                );
            }
            answer.notes.push(note);
        } else {
            self.write(uncommitted, tip)?;
            answer.outcome = if existed {
                SandboxTakeOutcome::FastForwarded
            } else {
                SandboxTakeOutcome::Created
            };
        }
        Ok(())
    }

    /// Refuses when the last export brought nothing and no earlier one holds
    /// work, which would otherwise read as nothing to take.
    fn require_work(&self, result: &SandboxResult) -> Result<(), ProtocolError> {
        if result.commit != self.sandbox.base_commit || result.snapshot.is_some() {
            return Ok(());
        }
        // Without commits, a snapshot that did not come out is all there was.
        let reason = result.commits_failure.as_ref().or_else(|| {
            result
                .snapshot_failure
                .as_ref()
                .filter(|_reason| result.snapshot_state == SandboxSnapshotState::Failed)
        });
        let Some(reason) = reason else {
            return Ok(());
        };
        Err(ProtocolError::new(
            ErrorClass::Runtime,
            SANDBOX_IMPORT_REFUSED_CODE,
            format!("the work of the session did not come out: {reason}"),
            Some(format!(
                "run `pohunek session resume {id}`, remove what the reason names, then \
                 `pohunek session stop {id}` and take again",
                id = self.session.0
            )),
        ))
    }

    /// The refusal of a take whose files run by themselves: it names what the
    /// take would write and gives the command that takes exactly that.
    fn needs_confirmation(
        &self,
        flagged: &SandboxNames,
        state: &SandboxTakeState,
        uncommitted: bool,
        behind: bool,
    ) -> ProtocolError {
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
        // The refusal carries no notes of its own.
        if behind {
            listed = format!("{listed}; {OUTSIDE_NOTE}");
        }
        let (what, parts) = if uncommitted {
            ("the commits and uncommitted changes hold", "both parts")
        } else {
            ("the commits hold", "\"Committed changes\"")
        };
        let id = &self.session.0;
        let mut command = format!("pohunek sandbox take {id}");
        if self.branch != self.sandbox.branch {
            command = format!("{command} --branch {}", shell_word(&self.branch));
        }
        if uncommitted {
            command.push_str(" --uncommitted");
        }
        let expected = [
            state.commit.as_str(),
            state.snapshot.as_deref().unwrap_or_default(),
            state.branch_at.as_deref().unwrap_or_default(),
        ]
        .join(":");
        ProtocolError::new(
            ErrorClass::Runtime,
            SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE,
            format!("{what} files that tools run by themselves: {listed}"),
            Some(format!(
                "read them under {parts} of `pohunek session diff {id}`; then \
                 `{command} --expect {expected} --accept-auto-run-files` takes what this refusal \
                 is about"
            )),
        )
    }

    /// Fills in what came out: the counts and the files to be decided on.
    /// Says of the commits alone, and with the uncommitted files, whether a
    /// link of them leads to what was not examined.
    fn describe(
        &self,
        base: &str,
        result: &SandboxResult,
        branch_at: Option<&str>,
        answer: &mut SandboxTakeResult,
    ) -> Result<[bool; 2], ProtocolError> {
        answer.commits = self.commits(base, &result.commit)?;
        // What ran by itself on the branch already. A commit the result
        // repository lacks is one the take does not build on, which is refused
        // later.
        let held = match branch_at {
            Some(at) if self.has_commit(at)? => {
                let ran: BTreeSet<Vec<u8>> = self.auto_run(base, at)?.paths.into_iter().collect();
                Some((at, ran))
            }
            _ => None,
        };
        let mut incomplete = false;
        let mut unheld = |to: &str| -> Result<(BTreeSet<Vec<u8>>, bool), ProtocolError> {
            let found = self.auto_run(base, to)?;
            incomplete |= found.incomplete;
            let outside = found.outside;
            let mut flagged: BTreeSet<Vec<u8>> = found.paths.into_iter().collect();
            // A file that ran by itself on the branch, and is the same in
            // content and mode, is not asked about again. A link to what was
            // not examined is: the same link can lead to other content.
            if let Some((at, ran)) = &held {
                let differing: BTreeSet<Vec<u8>> = self
                    .results
                    .changes(at, to)
                    .map_err(failed)?
                    .into_iter()
                    .map(|change| change.path)
                    .collect();
                flagged.retain(|path| {
                    outside.contains(path) || differing.contains(path) || !ran.contains(path)
                });
            }
            Ok((flagged, !outside.is_empty()))
        };
        let (mut flagged, committed_behind) = unheld(&result.commit)?;
        let mut behind = committed_behind;
        answer.auto_run = names(flagged.iter().map(Vec::as_slice));
        if let Some(snapshot) = &result.snapshot {
            // The commits go with the snapshot, so a file the working tree no
            // longer has still lands in the branch.
            let (loose, loose_behind) = unheld(snapshot)?;
            flagged.extend(loose);
            behind |= loose_behind;
            let uncommitted = self
                .results
                .changes(&result.commit, snapshot)
                .map_err(failed)?;
            answer.uncommitted = names(uncommitted.iter().map(|change| change.path.as_slice()));
        }
        answer.auto_run_uncommitted = names(flagged.iter().map(Vec::as_slice));
        if incomplete {
            answer.notes.push(UNFOLLOWED_NOTE.to_owned());
        }
        if behind {
            answer.notes.push(OUTSIDE_NOTE.to_owned());
        }
        if answer.commits > 1 || (answer.commits > 0 && result.snapshot.is_some()) {
            answer.notes.push(
                "files are compared at the ends only: what the commits in between changed and \
                 changed back was not examined"
                    .to_owned(),
            );
        }
        Ok([committed_behind, behind])
    }

    /// Refuses a branch that is in use, or holds what `tip` does not build on.
    fn require_writable(
        &self,
        branch_at: Option<&str>,
        tip: &str,
        replaces: bool,
    ) -> Result<(), ProtocolError> {
        self.require_unheld()?;
        match branch_at {
            Some(at) if !self.is_ancestor(at, tip)? && !replaces => Err(self.diverged(at)),
            Some(_) => Ok(()),
            None => self.require_free_name(),
        }
    }

    /// Refuses a branch that `branch_holder` says a worktree holds: checked
    /// out, or a rebase, a bisect or a `--update-refs` on it.
    fn require_unheld(&self) -> Result<(), ProtocolError> {
        let held = crate::worktree::branch_holder(&self.repository, &self.scope, &self.branch)
            .map_err(failed)?;
        match held {
            None => Ok(()),
            Some(crate::worktree::Holder::CheckedOut) => Err(ProtocolError::new(
                ErrorClass::Runtime,
                SANDBOX_BRANCH_CHECKED_OUT_CODE,
                format!("branch {:?} is checked out in a worktree", self.branch),
                Some("give another branch with `--branch`".to_owned()),
            )),
            Some(crate::worktree::Holder::Operation(operation)) => Err(ProtocolError::new(
                ErrorClass::Runtime,
                SANDBOX_BRANCH_CHECKED_OUT_CODE,
                format!(
                    "branch {:?} is being {} in a worktree",
                    self.branch,
                    operation.participle()
                ),
                Some("give another branch with `--branch`".to_owned()),
            )),
        }
    }

    /// The snapshot id `branch_at` names when the branch may be replaced by a
    /// later take: it names exactly the snapshot an earlier take wrote, and
    /// the commit taken then is an ancestor of `tip`, so nothing taken before
    /// is lost.
    fn replaceable(
        &self,
        branch_at: Option<&str>,
        tip: &str,
    ) -> Result<Option<String>, ProtocolError> {
        let Some(taken) = &self.sandbox.taken else {
            return Ok(None);
        };
        let Some(snapshot) = taken.snapshot.clone() else {
            return Ok(None);
        };
        if branch_at != Some(snapshot.as_str()) {
            return Ok(None);
        }
        if !self.is_ancestor(&taken.commit, tip)? {
            return Ok(None);
        }
        Ok(Some(snapshot))
    }

    /// Replaces the branch at `old` with `tip` from the result repository:
    /// fetches the source commit without a destination ref, re-checks that
    /// nothing holds the branch, then compare-and-swaps the branch in one
    /// `update-ref --stdin` transaction. A lost race is
    /// `sandbox_result_changed`, leaving the owner's branch untouched.
    fn replace_tip(&self, old: &str, tip: &str, snapshot: bool) -> Result<(), ProtocolError> {
        let source = if snapshot { SNAPSHOT_REF } else { RESULT_REF };
        // git fetches the name, and the checks above were about the id.
        let named = self.read_result(&["rev-parse", "--verify", "--quiet", source])?;
        if String::from_utf8_lossy(&named).trim() != tip {
            return Err(changed());
        }
        let results = self
            .results
            .directory
            .to_str()
            .ok_or_else(|| failed("the result repository's path is not UTF-8".to_owned()))?;
        let mut command = owner_command(&self.repository, &self.scope).map_err(failed)?;
        limit_result_git(&mut command);
        command.args([
            "-c",
            "protocol.file.allow=always",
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
            source,
        ]);
        let output = run_output_bounded(command, FETCH_TIMEOUT).map_err(failed)?;
        if !output.status.success() {
            return Err(git_failure(&output));
        }
        self.require_unheld()?;
        let refname = self.full_branch();
        let script = format!("start\nupdate {refname} {tip} {old}\nprepare\ncommit\n");
        let output = owner_input(
            &self.repository,
            &self.scope,
            &["update-ref", "--stdin"],
            script.as_bytes(),
        )?;
        if output.status.success() {
            return Ok(());
        }
        // A compare-and-swap that no longer matches means the branch moved
        // after it was checked; the owner's branch is left as it was.
        if self.branch_at()?.as_deref() == Some(old) {
            return Err(git_failure(&output));
        }
        Err(changed())
    }

    /// Refuses a name that git cannot create beside the branches there are:
    /// `a` and `a/b` cannot both be.
    fn require_free_name(&self) -> Result<(), ProtocolError> {
        let taken = |existing: &str| {
            ProtocolError::new(
                ErrorClass::Runtime,
                "invalid_branch",
                format!(
                    "branch {:?} cannot be created while branch {existing:?} exists",
                    self.branch
                ),
                Some("give another name with `--branch`".to_owned()),
            )
        };
        for (at, _) in self.branch.match_indices('/') {
            let parent = &self.branch[..at];
            if self.ref_at(&format!("refs/heads/{parent}"))?.is_some() {
                return Err(taken(parent));
            }
        }
        let below = format!("{}/", self.full_branch());
        let listed = self.owner(&[
            "for-each-ref",
            "--count=1",
            "--format=%(refname:short)",
            &below,
        ])?;
        if !listed.status.success() {
            return Err(git_failure(&listed));
        }
        match String::from_utf8_lossy(&listed.stdout).trim() {
            "" => Ok(()),
            child => Err(taken(child)),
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
        let Some(result) = &self.sandbox.result else {
            return Vec::new();
        };
        let mut notes = missing(result);
        if notes.is_empty() && !self.sandbox.fully_exported {
            let note = if self.live {
                "the session still runs: what it does from now on is not included"
            } else {
                "not everything on the session's disk came out"
            };
            notes.push(note.to_owned());
        }
        notes
    }

    fn owner(&self, args: &[&str]) -> Result<Output, ProtocolError> {
        owner_output(&self.repository, &self.scope, args)
    }

    /// git in the result repository, which has to succeed: a list that is cut
    /// or missing says nothing about what it would hold.
    fn read_result(&self, args: &[&str]) -> Result<Vec<u8>, ProtocolError> {
        let output = self.results.run(args).map_err(failed)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(git_failure(&output))
        }
    }

    /// What the ref `name` of the owner's repository points at.
    fn ref_at(&self, name: &str) -> Result<Option<String>, ProtocolError> {
        let output = self.owner(&["rev-parse", "--verify", "--quiet", name])?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => Err(git_failure(&output)),
        }
    }

    fn branch_at(&self) -> Result<Option<String>, ProtocolError> {
        self.ref_at(&self.full_branch())
    }

    /// Whether the result repository holds `commit`.
    fn has_commit(&self, commit: &str) -> Result<bool, ProtocolError> {
        let present = self
            .results
            .run(&["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .map_err(failed)?;
        Ok(present.status.success())
    }

    /// Whether `tip` builds on `commit`. A commit the result repository lacks
    /// is one it does not build on.
    fn is_ancestor(&self, commit: &str, tip: &str) -> Result<bool, ProtocolError> {
        if !self.has_commit(commit)? {
            return Ok(false);
        }
        let output = self
            .results
            .run(&["merge-base", "--is-ancestor", commit, tip])
            .map_err(failed)?;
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

    /// The changed files of `to` that something runs or follows by itself.
    fn auto_run(&self, base: &str, to: &str) -> Result<AutoRun, ProtocolError> {
        let changes = self.results.changes(base, to).map_err(failed)?;
        self.results.auto_run(&changes, to).map_err(failed)
    }

    /// Fetches the result or the snapshot into the branch. git itself refuses
    /// an update that is no fast-forward and a branch that is in use.
    fn write(&self, snapshot: bool, tip: &str) -> Result<(), ProtocolError> {
        let source = if snapshot { SNAPSHOT_REF } else { RESULT_REF };
        // git fetches the name, and the checks above were about the id.
        let named = self.read_result(&["rev-parse", "--verify", "--quiet", source])?;
        if String::from_utf8_lossy(&named).trim() != tip {
            return Err(changed());
        }
        let refspec = format!("{source}:{}", self.full_branch());
        let results = self
            .results
            .directory
            .to_str()
            .ok_or_else(|| failed("the result repository's path is not UTF-8".to_owned()))?;
        let mut command = owner_command(&self.repository, &self.scope).map_err(failed)?;
        limit_result_git(&mut command);
        command.args([
            "-c",
            // The owner's choice for transports does not reach this fetch of a
            // directory the daemon wrote.
            "protocol.file.allow=always",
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
            return Ok(());
        }
        let mut refused = git_failure(&output);
        refused.recover = Some("give another branch with `--branch`".to_owned());
        Err(refused)
    }
}

/// The first [`MAX_SANDBOX_TAKE_NAMES`] of `paths` and how many follow. One
/// that would leave no room for those after it is shown shortened.
fn names<'a>(paths: impl Iterator<Item = &'a [u8]>) -> SandboxNames {
    let mut paths: Vec<&[u8]> = paths.collect();
    let omitted = paths.len().saturating_sub(MAX_SANDBOX_TAKE_NAMES);
    paths.truncate(MAX_SANDBOX_TAKE_NAMES);
    let short: Vec<(SandboxName, usize)> = paths.iter().map(|path| sized(short(path))).collect();
    let mut reserved: usize = short.iter().map(|(_, length)| length).sum();
    let mut room = MAX_NAMES_BYTES;
    let names = paths
        .iter()
        .zip(short)
        .map(|(path, (short, short_length))| {
            reserved -= short_length;
            let left = room.saturating_sub(reserved);
            // The hexadecimal form alone takes twice the name's length.
            let whole = (path.len() < left / 2).then(|| sized(whole(path)));
            let (name, length) = whole
                .filter(|(_, length)| *length <= left)
                .unwrap_or((short, short_length));
            room = room.saturating_sub(length);
            name
        })
        .collect();
    SandboxNames {
        names,
        omitted: u32::try_from(omitted).unwrap_or(u32::MAX),
    }
}

/// `name` and the bytes it takes in an answer.
fn sized(name: SandboxName) -> (SandboxName, usize) {
    // Two strings always serialize.
    let length = serde_json::to_string(&name).map_or(usize::MAX, |json| json.len());
    (name, length)
}

fn whole(path: &[u8]) -> SandboxName {
    SandboxName {
        name: quoted_guest_name(path),
        bytes: hex(path),
    }
}

/// `path` with its middle left out and marked so. It carries no bytes: they
/// would read as the whole name.
fn short(path: &[u8]) -> SandboxName {
    let Some(cut) = path
        .len()
        .checked_sub(SHORT_HEAD_BYTES + SHORT_TAIL_BYTES)
        .filter(|cut| *cut > 0)
    else {
        return whole(path);
    };
    SandboxName {
        name: format!(
            "{}[... {cut} bytes shortened ...]{}",
            quoted_guest_name(&path[..SHORT_HEAD_BYTES]),
            quoted_guest_name(&path[path.len() - SHORT_TAIL_BYTES..])
        ),
        bytes: String::new(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        // Writing into a `String` cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Notes in `result` that recording a take failed: the branch is written
/// already, so an error would deny that.
fn apply_record_taken(result: &mut SandboxTakeResult, recorded: Result<(), ProtocolError>) {
    if let Err(error) = recorded {
        result.notes.push(format!(
            "that this was taken is not recorded: {}",
            error.msg.escape_debug()
        ));
    }
}

fn changed() -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        SANDBOX_RESULT_CHANGED_CODE,
        "the session's work or the branch changed after it was shown",
        Some("run `pohunek sandbox take` again".to_owned()),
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

#[cfg(test)]
#[path = "take_tests.rs"]
mod tests;
