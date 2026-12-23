//! The takeover of the repository hook scripts a project already uses.
//!
//! A project record migrated from a schema without permissions carries
//! `hooks_takeover`. Before any hook can fire, the daemon allows the scripts in
//! use and clears the marker in one write, so a killed start repeats it and it
//! never runs twice. A project registered later has no marker: whatever it holds
//! is asked about.
//!
//! In use, oldest first because a full list drops its oldest entry: the latest
//! script changes in the history of the base branches and their tips, then every
//! worktree and session directory, then the main checkout. A checkout, the main
//! one included, is left out when it has stored sessions and all of them skip
//! the in-repo layer. The history of a main checkout left out is that of the
//! project's base and the remote's default only, not of its `HEAD`.

// Rust guideline compliant 2026-06-26

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use pohunek_service_config::repo_hooks::{self, Script};
use protocol::{RepoHookKind, RepoHookScript};
use tracing::{info, warn};

use super::{parse_worktrees_porcelain, ProjectManager};
use crate::runtime::SearchPath;
use crate::session::SessionRegistry;
use crate::store::{ProjectRecord, ResumeBinding, SessionRecord, Store, WorktreeBinding};
use crate::worktree::{
    canonical_or_original, hook_places, LazyFetch, RepositoryObject, RepositoryReader,
};

/// The time the whole takeover may take. The daemon is not ready until it ends,
/// and a start is given 60 s.
const TAKEOVER_BOUND: Duration = Duration::from_secs(20);

/// The time one project may hold a reader. A repository that hangs gives its
/// reader up after it, so it costs no other project its scripts.
const PROJECT_BOUND: Duration = Duration::from_secs(5);

/// Projects read at the same time: enough for a host with many projects to be
/// read well within [`TAKEOVER_BOUND`] without starting a git process for each
/// at once.
const READERS: usize = 8;

/// Commits of the base branches' history whose scripts are taken over. Each
/// changes at least one script, and a permission holds 64.
const HISTORY_COMMITS: &str = "64";

/// The paths a repository keeps hook scripts at, as `git log` limits to them.
const HOOK_PATHSPECS: [&str; 2] = [".pohunek/hooks", ".pohunek/setup"];

/// Test seam (`test-util`): the repository whose project has no bound of its
/// own, with the takeover's raised to match, so a scenario that holds other
/// repositories stuck does not race a slow host.
#[cfg(any(test, feature = "test-util"))]
const UNBOUNDED_ENV: &str = "POHUNEK_TEST_TAKEOVER_UNBOUNDED_REPOSITORY";

#[cfg(any(test, feature = "test-util"))]
const UNBOUNDED: Duration = Duration::from_secs(600);

/// The time bounds of one takeover.
#[derive(Debug)]
struct Limits {
    takeover: Duration,
    unbounded: Option<PathBuf>,
}

impl Limits {
    fn current() -> Self {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(repository) = std::env::var_os(UNBOUNDED_ENV) {
            return Self {
                takeover: UNBOUNDED,
                unbounded: Some(PathBuf::from(repository)),
            };
        }
        Self {
            takeover: TAKEOVER_BOUND,
            unbounded: None,
        }
    }

    fn project(&self, project: &ProjectRecord) -> Duration {
        if self.unbounded.as_ref() == Some(&project.repo_root) {
            self.takeover
        } else {
            PROJECT_BOUND
        }
    }
}

/// Takes over the scripts of every marked project of `sessions`.
///
/// Returns once every project is taken over or given up. The caller awaits it
/// before the registry adopts a worker or serves a request, so no hook can fire
/// ahead of it.
pub async fn take_over_repo_hooks(sessions: &SessionRegistry) {
    let Some(projects) = sessions.projects() else {
        return;
    };
    let search_path = sessions.refreshed_search_path().await;
    let taken = tokio::task::spawn_blocking(move || take_over(&projects, &search_path)).await;
    if let Err(error) = taken {
        warn!(%error, "the takeover of repository hook scripts did not finish");
    }
}

/// The stored records that name the directories a project was used in.
#[derive(Debug, Default)]
struct Records {
    worktrees: Vec<WorktreeBinding>,
    sessions: Vec<SessionRecord>,
    resumes: Vec<ResumeBinding>,
}

impl Records {
    fn load(store: &Store) -> std::io::Result<Self> {
        Ok(Self {
            worktrees: store.load_worktrees()?,
            sessions: store.load_sessions()?,
            resumes: store.load_resume()?,
        })
    }

    /// The root of every worktree a stored record names.
    fn worktree_roots(&self) -> impl Iterator<Item = &Path> {
        let bound = self.worktrees.iter().map(|binding| binding.path.as_path());
        let sessions = self
            .sessions
            .iter()
            .filter_map(|record| record.info.worktree_path.as_deref());
        bound.chain(sessions)
    }

    /// Every directory a session of `project` used, each with whether that
    /// session skips the in-repo hook layer.
    fn directories(&self, project: &str) -> Vec<(&Path, bool)> {
        let ours = |id: Option<&String>| id.is_some_and(|id| id == project);
        // A worktree session that runs the layer also runs the `pre-create` and
        // `post-remove` scripts of the repository it was made from.
        let bound = self
            .worktrees
            .iter()
            .filter(|binding| ours(binding.project_id.as_ref()))
            .flat_map(|binding| {
                let skip = binding.skip_repo_hooks;
                let source = (!skip).then_some(binding.repository.as_path());
                std::iter::once(binding.path.as_path())
                    .chain(source)
                    .map(move |directory| (directory, skip))
            });
        let sessions = self
            .sessions
            .iter()
            .filter(|record| ours(record.info.project_id.as_ref()))
            .flat_map(|record| {
                let skip = record.info.skip_repo_hooks;
                std::iter::once(record.info.cwd.as_path())
                    .chain(record.info.worktree_path.as_deref())
                    .map(move |directory| (directory, skip))
            });
        let resumes = self
            .resumes
            .iter()
            .filter(|binding| ours(binding.project_id.as_ref()))
            .map(|binding| (binding.cwd.as_path(), binding.skip_repo_hooks));
        bound.chain(sessions).chain(resumes).collect()
    }
}

/// Where a script was found, oldest first: the order it is allowed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    History,
    Worktree,
    MainCheckout,
}

/// What the reader of one project sends.
#[derive(Debug)]
enum Read {
    Scripts(usize, Source, Vec<RepoHookScript>),
    /// The reader ended; an error names what it could not read.
    Done(usize, Result<(), String>),
}

/// The scripts read of one project so far.
type Found = Vec<(Source, RepoHookScript)>;

fn take_over(projects: &ProjectManager, search_path: &SearchPath) {
    let marked: Vec<ProjectRecord> = match projects.store().load_projects() {
        Ok(records) => records
            .into_iter()
            .filter(|record| record.hooks_takeover)
            .collect(),
        Err(error) => {
            warn!(%error, "projects cannot be read; their hook scripts are taken over at the next start");
            return;
        }
    };
    if marked.is_empty() {
        return;
    }
    let records = match Records::load(projects.store()) {
        Ok(records) => Arc::new(records),
        Err(error) => {
            warn!(%error, "sessions cannot be read; hook scripts are taken over at the next start");
            return;
        }
    };
    let limits = Limits::current();
    let deadline = Instant::now() + limits.takeover;
    // At most `READERS` readers at a time, each with its own end. Readers never
    // write the store; one past its end is left behind and what it sends is
    // dropped.
    let (sender, receiver) = mpsc::channel();
    let mut found: Vec<Found> = marked.iter().map(|_| Vec::new()).collect();
    let mut running: HashMap<usize, Instant> = HashMap::new();
    let mut next = 0;
    loop {
        while running.len() < READERS && next < marked.len() && Instant::now() < deadline {
            let index = next;
            next += 1;
            let end = deadline.min(Instant::now() + limits.project(&marked[index]));
            let (project, records) = (marked[index].clone(), Arc::clone(&records));
            let (search_path, sender) = (search_path.clone(), sender.clone());
            let spawned = std::thread::Builder::new()
                .name("hook-takeover".to_owned())
                .spawn(move || {
                    let outcome =
                        read_project(&project, &records, &search_path, end, |source, scripts| {
                            // The receiver is gone once the takeover ended.
                            let _ = sender.send(Read::Scripts(index, source, scripts));
                        });
                    let _ = sender.send(Read::Done(index, outcome));
                });
            match spawned {
                Ok(_detached) => {
                    running.insert(index, end);
                }
                Err(error) => {
                    let failed = Err(format!("no thread to read them: {error}"));
                    finish(projects, &marked[index], Vec::new(), failed);
                }
            }
        }
        let Some(&wake) = running.values().min() else {
            break;
        };
        match receiver.recv_timeout(wake.saturating_duration_since(Instant::now())) {
            Ok(Read::Scripts(index, source, scripts)) => {
                if running.contains_key(&index) {
                    found[index].extend(scripts.into_iter().map(|script| (source, script)));
                }
            }
            Ok(Read::Done(index, outcome)) => {
                if running.remove(&index).is_some() {
                    let scripts = std::mem::take(&mut found[index]);
                    finish(projects, &marked[index], scripts, outcome);
                }
            }
            // The channel cannot close: `sender` lives as long as this loop.
            Err(_elapsed) => {
                let now = Instant::now();
                let late: Vec<usize> = running
                    .iter()
                    .filter_map(|(&index, &end)| (end <= now).then_some(index))
                    .collect();
                for index in late {
                    running.remove(&index);
                    let scripts = std::mem::take(&mut found[index]);
                    let late = Err("reading it took too long".to_owned());
                    finish(projects, &marked[index], scripts, late);
                }
            }
        }
    }
    for project in &marked[next..] {
        let unread = Err("the takeover ran out of time before reading it".to_owned());
        finish(projects, project, Vec::new(), unread);
    }
}

/// Allows what was read of `project`, oldest first, and clears its marker.
fn finish(
    projects: &ProjectManager,
    project: &ProjectRecord,
    mut scripts: Found,
    outcome: Result<(), String>,
) {
    let project_id = project.id();
    // Stable, so scripts of one source keep the order they were read in.
    scripts.sort_by_key(|(source, _)| *source);
    let scripts = scripts.into_iter().map(|(_, script)| script).collect();
    // The record holds each content once and drops its oldest past the limit,
    // so it may keep fewer scripts than were read.
    let kept = match projects.finish_takeover(&project.git_common_dir, scripts) {
        Ok(kept) => kept,
        Err(error) => {
            warn!(%project_id, %error, "the hook scripts in use cannot be recorded");
            return;
        }
    };
    match outcome {
        Ok(()) => info!(%project_id, scripts = kept, "took over the hook scripts in use"),
        Err(reason) => warn!(
            %project_id,
            scripts = kept,
            %reason,
            "took over only a part of the hook scripts in use; the rest is asked about"
        ),
    }
}

/// Reads the scripts `project` uses and hands them to `found`.
///
/// The files of the stored directories and of the main checkout are read first:
/// they need no git, so a repository git cannot answer for still keeps them.
///
/// # Errors
///
/// What could not be read; everything else is still handed over.
fn read_project(
    project: &ProjectRecord,
    records: &Records,
    search_path: &SearchPath,
    end: Instant,
    mut found: impl FnMut(Source, Vec<RepoHookScript>),
) -> Result<(), String> {
    let main = canonical_or_original(&project.repo_root);

    // Checkout root -> whether any session in it runs the in-repo layer.
    let mut used: HashMap<PathBuf, bool> = HashMap::new();
    let mut stored: Vec<PathBuf> = Vec::new();
    let removed: Vec<PathBuf> = records
        .worktree_roots()
        .map(canonical_or_original)
        .filter(|root| !root.exists())
        .collect();
    for (directory, skip) in records.directories(&project.id()) {
        let directory = canonical_or_original(directory);
        // A removed directory has no checkout of its own to be judged by. It
        // says nothing about the one around it when it was a worktree. Any
        // other may have been part of that checkout, so there only its switch
        // counts, which can leave a checkout out and never take it over.
        let was_worktree = || removed.iter().any(|root| directory.starts_with(root));
        if !directory.exists() && (!skip || was_worktree()) {
            continue;
        }
        *used.entry(checkout_root(&directory)).or_default() |= !skip;
        if !stored.contains(&directory) {
            stored.push(directory);
        }
    }
    let left_out = |directory: &Path| used.get(&checkout_root(directory)) == Some(&false);
    stored.retain(|directory| *directory != main && !left_out(directory));
    for directory in &stored {
        found(Source::Worktree, directory_scripts(directory));
    }
    let main_left_out = left_out(&main);
    if !main_left_out {
        found(Source::MainCheckout, directory_scripts(&project.repo_root));
    }

    let reader = RepositoryReader::new(&project.repo_root, search_path, end, LazyFetch::Never);
    let listed = reader.run(&["worktree", "list", "--porcelain", "-z"], None)?;
    let listed = parse_worktrees_porcelain(&String::from_utf8_lossy(&listed));
    let mut directories = stored;
    for worktree in listed.iter().filter(|worktree| !worktree.bare) {
        let directory = canonical_or_original(&worktree.path);
        if directory != main && !directories.contains(&directory) && !left_out(&directory) {
            found(Source::Worktree, directory_scripts(&directory));
            directories.push(directory);
        }
    }
    let history = read_history(&reader, project, &directories, main_left_out)?;
    found(Source::History, history);
    Ok(())
}

/// The root of the checkout `directory` lies in: its nearest ancestor with a
/// `.git` entry, which needs no git to answer; `directory` itself without one.
fn checkout_root(directory: &Path) -> PathBuf {
    directory
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(directory)
        .to_path_buf()
}

/// The scripts the files of `directory` hold.
fn directory_scripts(directory: &Path) -> Vec<RepoHookScript> {
    RepoHookKind::ALL
        .into_iter()
        .filter_map(|event| match repo_hooks::read(directory, event) {
            Script::Ready { sha256, .. } => Some(RepoHookScript { event, sha256 }),
            Script::Absent | Script::Unusable { .. } => None,
        })
        .collect()
}

/// The scripts of the base branches, oldest first: those their last commits
/// added or changed, then those their tips hold.
///
/// The tips are read besides the history because `git log` prints no change for
/// a merge and ends after [`HISTORY_COMMITS`] commits.
fn read_history(
    reader: &RepositoryReader,
    project: &ProjectRecord,
    directories: &[PathBuf],
    main_left_out: bool,
) -> Result<Vec<RepoHookScript>, String> {
    let tips = base_tips(reader, project, main_left_out)?;
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let holds: Vec<String> = tips.iter().map(|tip| format!("{tip}:.pohunek")).collect();
    let used = std::iter::once(&project.repo_root)
        .chain(directories)
        .any(|directory| directory.join(".pohunek").exists())
        || reader
            .objects(&holds)?
            .iter()
            .any(|object| *object != RepositoryObject::Missing);
    if !used {
        return Ok(Vec::new());
    }
    let mut log = vec![
        "log",
        "-n",
        HISTORY_COMMITS,
        "--no-show-signature",
        "--format=commit %H",
        "--name-only",
        "--no-renames",
        "--diff-filter=AM",
    ];
    log.extend(tips.iter().map(String::as_str));
    log.push("--");
    log.extend(HOOK_PATHSPECS);
    let output = reader.run(&log, None)?;
    let events: HashMap<String, RepoHookKind> =
        hook_places().map(|(event, path)| (path, event)).collect();
    let mut commits: Vec<Vec<(String, String)>> = Vec::new();
    let mut commit = "";
    let output = String::from_utf8_lossy(&output);
    for line in output.lines() {
        if let Some(id) = line.strip_prefix("commit ") {
            commit = id;
            commits.push(Vec::new());
        } else if let (true, Some(places)) = (events.contains_key(line), commits.last_mut()) {
            places.push((commit.to_owned(), line.to_owned()));
        }
    }
    let mut places: Vec<(String, String)> = commits.into_iter().rev().flatten().collect();
    for tip in &tips {
        places.extend(hook_places().map(|(_, path)| (tip.clone(), path)));
    }
    let scripts = reader.scripts(&places)?;
    Ok(places
        .iter()
        .zip(scripts)
        .filter_map(|((_, path), script)| match script {
            Script::Ready { sha256, .. } => Some(RepoHookScript {
                event: events[path],
                sha256,
            }),
            Script::Absent | Script::Unusable { .. } => None,
        })
        .collect())
}

/// The commits of the base branches: the main checkout's `HEAD` unless that
/// checkout is left out, the remote's default branch and the project's base,
/// local and of `origin`.
fn base_tips(
    reader: &RepositoryReader,
    project: &ProjectRecord,
    main_left_out: bool,
) -> Result<Vec<String>, String> {
    let mut branches = vec!["origin/HEAD".to_owned()];
    if !main_left_out {
        branches.push("HEAD".to_owned());
        // A detached HEAD names no branch.
        let head = reader
            .run(&["symbolic-ref", "--quiet", "--short", "HEAD"], None)
            .map(|output| String::from_utf8_lossy(&output).trim().to_owned());
        branches.extend(head.ok().map(|branch| format!("origin/{branch}")));
    }
    if let Some(base) = &project.default_base_branch {
        branches.push(base.clone());
        branches.push(format!("origin/{base}"));
    }
    let names: Vec<String> = branches
        .iter()
        .map(|branch| format!("{branch}^{{commit}}"))
        .collect();
    let mut tips: Vec<String> = reader
        .objects(&names)?
        .into_iter()
        .filter_map(|object| match object {
            RepositoryObject::Found { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    tips.sort();
    tips.dedup();
    Ok(tips)
}
