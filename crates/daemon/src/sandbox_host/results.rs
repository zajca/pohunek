//! Taking in what a session's guest exported: the import runs in the provider,
//! and the accepted work lands in a bare repository of the session that only
//! the host writes.

// Rust guideline compliant 2026-12-23

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;

use pohunek_sandbox::control::LoginUsage;
use pohunek_sandbox::host_command::{Action, Reply};
use pohunek_sandbox::import::{Answer, Verdict};
use pohunek_sandbox::InstanceId;
use protocol::{ProtocolError, SandboxRefusedConnection};

use super::{refused, seed, unavailable, SandboxHost};
use crate::runtime::lifecycle::LifecycleGuard;

/// Directory of the result repositories, one per session.
const RESULTS: &str = "results";
/// The ref of the last accepted commits.
pub const RESULT_REF: &str = "refs/pohunek/result";
/// The ref of the last accepted snapshot; absent for a clean working tree.
pub const SNAPSHOT_REF: &str = "refs/pohunek/snapshot";

/// Address space of each git the host runs on a result repository. The paths
/// of an imported tree are limited, so only a defect gets near it.
#[cfg(target_os = "linux")]
const RESULT_GIT_ADDRESS_SPACE: u64 = 4 * 1024 * 1024 * 1024;
/// Settings that keep such a git within that space on a large repository: by
/// default it maps packs without limit and reserves room for a thread per
/// processor.
const RESULT_GIT_SETTINGS: [(&str, &str); 3] = [
    ("core.packedGitWindowSize", "32m"),
    ("core.packedGitLimit", "512m"),
    ("pack.threads", "1"),
];

/// Exclusive use of one session's export and result repository.
pub(crate) type ResultsHold = LifecycleGuard;

/// Gives `command`, a git that reads a result repository, its limits. Called
/// before the subcommand is added; what git starts inherits the space limit.
pub(crate) fn limit_result_git(command: &mut std::process::Command) {
    for (key, value) in RESULT_GIT_SETTINGS {
        command.arg("-c").arg(format!("{key}={value}"));
    }
    limit_address_space(command);
}

#[cfg(target_os = "linux")]
#[expect(unsafe_code, reason = "pre_exec sets the limit of the child alone")]
fn limit_address_space(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;

    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

    let allowed = getrlimit(Resource::As)
        .maximum
        .map_or(RESULT_GIT_ADDRESS_SPACE, |maximum| {
            maximum.min(RESULT_GIT_ADDRESS_SPACE)
        });
    let limit = Rlimit {
        current: Some(allowed),
        maximum: Some(allowed),
    };
    // SAFETY: the closure makes one system call and touches no memory of the
    // parent.
    unsafe {
        command.pre_exec(move || Ok(setrlimit(Resource::As, limit)?));
    }
}

/// Sandboxed sessions run on Linux only, so no other host has a result to read.
#[cfg(not(target_os = "linux"))]
fn limit_address_space(_command: &mut std::process::Command) {}

/// One import that has to be recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    /// What the import jail made of the transfers.
    pub answer: Answer,
    /// Whether nothing on the session's disk is newer than the export.
    pub complete: bool,
    /// When the export was stored; `None` when that cannot be read.
    pub exported_at: Option<SystemTime>,
}

impl SandboxHost {
    /// Waits for exclusive use of the export and result repository of session
    /// `id`.
    pub(crate) async fn hold_results(&self, id: &str) -> ResultsHold {
        self.results.acquire(id).await
    }

    /// When the export that the next import takes was stored.
    fn exported_at(&self, id: &str) -> Option<SystemTime> {
        let spool = self.spool(id);
        ["final", "live", "oversized", "claimed"]
            .iter()
            .find_map(|name| {
                fs::metadata(spool.join(name).join("commits"))
                    .and_then(|file| file.modified())
                    .ok()
            })
    }

    /// The result repository of session `id`, which may not exist.
    #[must_use]
    pub fn result_repository(&self, id: &str) -> PathBuf {
        self.config
            .directory
            .join(RESULTS)
            .join(format!("{id}.git"))
    }

    fn spool(&self, id: &str) -> PathBuf {
        self.state_directory()
            .join("instances")
            .join(id)
            .join("export")
    }

    /// Takes in what the guest of session `id` exported and the caller has not
    /// discarded, moving the refs of its result repository to what was
    /// accepted. `None` when there is nothing to take in.
    ///
    /// The export stays until [`Self::discard_export`], so a caller that fails
    /// to record the outcome imports it again. The caller holds the results of
    /// `id`.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error when the import cannot run.
    pub(crate) async fn import(
        &self,
        _held: &ResultsHold,
        id: &str,
        git: &Path,
    ) -> Result<Option<Imported>, ProtocolError> {
        if !self.spool(id).is_dir() {
            return Ok(None);
        }
        let exported_at = self.exported_at(id);
        let (files, instance) = self.addressed(id).await?;
        let failed = |what: String| unavailable(&what, "run `pohunek doctor`");
        let unrecorded =
            |error: io::Error| failed(format!("the export cannot be taken in: {error}"));
        let work = self.work_of(&instance).map_err(unrecorded)?;
        let seed = work.seed;
        let results = self.result_repository(id);
        create_result_repository(git, &results, &seed, work.commit.len())
            .await
            .map_err(unrecorded)?;
        let request = Action::Import {
            instance,
            seed,
            packs: results.join("objects/pack"),
        };
        let (answer, complete) = match self.ask(&files.images, request, None).await? {
            Reply::Imported { answer, complete } => (answer, complete),
            Reply::NothingExported => return Ok(None),
            reply => return Err(refused(reply)),
        };
        move_refs(git, &results, &work.commit, &answer)
            .await
            .map_err(unrecorded)?;
        Ok(Some(Imported {
            answer,
            complete,
            exported_at,
        }))
    }

    /// Drops what neither ref of the result repository of session `id` reaches,
    /// so it holds no more than the last commits and snapshot. Called once
    /// their ids are recorded, with the results held.
    ///
    /// # Errors
    ///
    /// Returns why git could not.
    pub(crate) async fn prune_results(
        &self,
        _held: &ResultsHold,
        id: &str,
        git: &Path,
    ) -> io::Result<()> {
        let mut command = seed::host_git(git);
        limit_result_git(command.as_std_mut());
        command
            .args(["-c", "repack.writeBitmaps=false"])
            .arg("--git-dir")
            .arg(self.result_repository(id))
            .args(["repack", "-a", "-d", "-l", "-q"]);
        run(&mut command).await
    }

    /// Asks the running machine of session `id` for an export of what it has
    /// now, and waits until it is stored. `false` when the machine gives none.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error when the machine cannot be asked.
    pub async fn request_export(&self, id: &str) -> Result<bool, ProtocolError> {
        let (files, instance) = self.addressed(id).await?;
        match self
            .ask(&files.images, Action::Export { instance }, None)
            .await?
        {
            Reply::Exported { published } => Ok(published),
            reply => Err(refused(reply)),
        }
    }

    /// Removes the export of session `id` that was imported, once its outcome
    /// is recorded.
    ///
    /// # Errors
    ///
    /// Returns the error of the removal.
    pub fn discard_export(&self, id: &str) -> io::Result<()> {
        match fs::remove_dir_all(self.spool(id).join("claimed")) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Removes the result repository of session `id`.
    ///
    /// # Errors
    ///
    /// Returns the error of the removal.
    pub(super) fn discard_results(&self, id: &InstanceId) -> io::Result<()> {
        match fs::remove_dir_all(self.result_repository(id.as_str())) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// The commits the seed of `instance` holds, from its record.
    fn work_of(&self, instance: &InstanceId) -> io::Result<SeededWork> {
        let record = self
            .state_directory()
            .join("instances")
            .join(instance.as_str())
            .join("instance.json");
        let record: serde_json::Value = serde_json::from_slice(&fs::read(record)?)?;
        let checkout = &record["plan"]["checkout"];
        let commit = checkout["commit"]
            .as_str()
            .ok_or_else(|| io::Error::other("the instance has no checkout"))?;
        let seed =
            seed::of_record(&record).ok_or_else(|| io::Error::other("the instance has no seed"))?;
        Ok(SeededWork {
            commit: commit.to_owned(),
            seed,
        })
    }
}

struct SeededWork {
    commit: String,
    /// The bare repository of the seed the instance was prepared with.
    seed: PathBuf,
}

/// A bare repository at `at` that sees the seed's objects, unless it is there.
/// Its `HEAD` names no commit, so nothing in the guest's work is read as
/// attributes of the repository.
async fn create_result_repository(
    git: &Path,
    at: &Path,
    seed: &Path,
    id_length: usize,
) -> io::Result<()> {
    let alternates = at.join("objects/info/alternates");
    if alternates.is_file() {
        return Ok(());
    }
    let format = if id_length == 64 { "sha256" } else { "sha1" };
    run(seed::host_git(git)
        .args(["init", "--quiet", "--bare", "--template="])
        .arg(format!("--object-format={format}"))
        .arg(at))
    .await?;
    fs::create_dir_all(at.join("objects/pack"))?;
    fs::create_dir_all(at.join("objects/info"))?;
    // In the repository too: a fetch from it reads it with its own settings.
    for (key, value) in RESULT_GIT_SETTINGS {
        run(seed::host_git(git)
            .arg("--git-dir")
            .arg(at)
            .args(["config", key, value]))
        .await?;
    }
    // The history of a shallow clone ends in the results where it does in
    // the seed; git takes that from no alternate.
    match fs::copy(seed.join("shallow"), at.join("shallow")) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut line = seed.join("objects").into_os_string();
    line.push("\n");
    fs::write(alternates, line.as_encoded_bytes())
}

/// Points the refs of `results` at what `answer` accepted. A refused transfer
/// leaves its ref as it was, and a failed snapshot the one that stands on the
/// same commit.
async fn move_refs(git: &Path, results: &Path, base: &str, answer: &Answer) -> io::Result<()> {
    let update = |name: &'static str, to: Option<String>| async move {
        let mut command = seed::host_git(git);
        limit_result_git(command.as_std_mut());
        command.arg("--git-dir").arg(results).arg("update-ref");
        match to {
            Some(commit) => command.arg(name).arg(commit),
            None => command.arg("-d").arg(name),
        };
        run(&mut command).await
    };
    let commit = match &answer.commits {
        Verdict::Accepted { tip, .. } => tip.clone(),
        Verdict::Unchanged => base.to_owned(),
        _ => return Ok(()),
    };
    let same = names(git, results, RESULT_REF, &commit).await?;
    update(RESULT_REF, Some(commit)).await?;
    match &answer.snapshot {
        Verdict::Accepted { tip, .. } => update(SNAPSHOT_REF, Some(tip.clone())).await,
        // A snapshot of other commits says nothing about these.
        Verdict::Unchanged => update(SNAPSHOT_REF, None).await,
        _ if !same => update(SNAPSHOT_REF, None).await,
        _ => Ok(()),
    }
}

/// Whether `name` of `results` points at `commit`.
async fn names(git: &Path, results: &Path, name: &str, commit: &str) -> io::Result<bool> {
    let mut command = seed::host_git(git);
    limit_result_git(command.as_std_mut());
    let output = command
        .arg("--git-dir")
        .arg(results)
        .args(["rev-parse", "--verify", "--quiet", name])
        .stdin(Stdio::null())
        .output()
        .await?;
    Ok(String::from_utf8_lossy(&output.stdout).trim() == commit)
}

async fn run(command: &mut tokio::process::Command) -> io::Result<()> {
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "git {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Largest list of refused connections that is read.
const MAX_REFUSALS_BYTES: u64 = 64 * 1024;

/// Largest usage record that is read.
const MAX_LOGIN_USAGE_BYTES: u64 = 64 * 1024;

impl SandboxHost {
    /// The connections the network of instance `id` refused, none when there
    /// is no list to read.
    pub(crate) async fn refused_connections(&self, id: &str) -> Vec<SandboxRefusedConnection> {
        let list = self
            .state_directory()
            .join("instances")
            .join(id)
            .join("refusals.json");
        tokio::task::spawn_blocking(move || {
            let mut content = Vec::new();
            std::fs::File::open(list)
                .and_then(|file| {
                    io::Read::read_to_end(
                        &mut io::Read::take(file, MAX_REFUSALS_BYTES),
                        &mut content,
                    )
                })
                .ok()
                .and_then(|_read| serde_json::from_slice(&content).ok())
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    }

    /// What the login of instance `id` has served, none when there is no
    /// record to read.
    pub(crate) async fn login_usage(&self, id: &str) -> Option<LoginUsage> {
        let record = self
            .state_directory()
            .join("instances")
            .join(id)
            .join("login.json");
        tokio::task::spawn_blocking(move || {
            let mut content = Vec::new();
            std::fs::File::open(record)
                .and_then(|file| {
                    io::Read::read_to_end(
                        &mut io::Read::take(file, MAX_LOGIN_USAGE_BYTES),
                        &mut content,
                    )
                })
                .ok()
                .and_then(|_read| serde_json::from_slice(&content).ok())
        })
        .await
        .ok()
        .flatten()
    }
}
