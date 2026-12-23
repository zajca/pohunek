//! The seed of a checkout: a bare repository with the history of the base
//! commit only, kept by the host, and the disk image the guest reads it from.

// Rust guideline compliant 2026-12-22

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

/// The ref of a seed, so nothing in it is unreachable.
const SEED_REF: &str = "refs/heads/base";
/// The ref of the second history of a seed that has one.
const EXTRA_REF: &str = "refs/heads/extra";
/// The file of a repository that names the commits its history is cut at.
const SHALLOW: &str = "shallow";
/// Characters of a boundary's digest in a seed's name.
const BOUNDARY_DIGEST_CHARS: usize = 16;
/// Characters of a SHA-256 object id; every other id is a SHA-1 one.
const SHA256_ID_CHARS: usize = 64;
/// The place of the seed among the read-only disks of a plan.
const SEED_DISK_PLACE: usize = 1;
/// How much of what a failed git said is kept.
const SAID_BYTES: usize = 4096;

/// The bare repository of the seed an instance record names, or `None` for a
/// record without one.
pub(super) fn of_record(record: &serde_json::Value) -> Option<PathBuf> {
    let disk = record["plan"]["read_only_disks"][SEED_DISK_PLACE]["path"].as_str()?;
    Some(Path::new(disk).with_extension("git"))
}

/// The commits at which `repository` cuts its history, sorted; none for a full
/// clone.
///
/// # Errors
///
/// Returns the error of git or of reading the list.
pub(super) async fn boundary(git: &Path, repository: &Path) -> io::Result<Vec<String>> {
    let output = host_git(git)
        .arg("-C")
        .arg(repository)
        .args(["rev-parse", "--git-path", SHALLOW])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if !output.status.success() {
        return Err(failed_with("rev-parse", output.status, &output.stderr));
    }
    let named = String::from_utf8_lossy(&output.stdout);
    match fs::read_to_string(repository.join(named.trim_end_matches('\n'))) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        list => {
            let mut commits: Vec<String> = list?.lines().map(str::to_owned).collect();
            commits.sort();
            Ok(commits)
        }
    }
}

/// The name of the seed of these commits, up to its extension. A history cut
/// at `boundary` is another seed than the full one of the same commits.
fn name_of(commit: &str, extra: Option<&str>, boundary: &[String]) -> String {
    let mut name = commit.to_owned();
    if let Some(extra) = extra {
        name = format!("{name}-{extra}");
    }
    if !boundary.is_empty() {
        let digest = super::hexadecimal(&Sha256::digest(boundary.join("\n")));
        name = format!("{name}-s{}", &digest[..BOUNDARY_DIGEST_CHARS]);
    }
    name
}

/// The bare repository of the seed of `commit`, under `seeds`, built from
/// `repository` unless it is there.
///
/// Nothing of the source but the objects `commit` reaches goes in: no other
/// ref, no stash, no configuration, hook or remote. Of a shallow clone the
/// seed is as shallow.
pub(super) async fn repository(
    git: &Path,
    seeds: &Path,
    repository: &Path,
    commit: &str,
    extra: Option<&str>,
) -> io::Result<PathBuf> {
    let boundary = boundary(git, repository).await?;
    let name = name_of(commit, extra, &boundary);
    let finished = seeds.join(format!("{name}.git"));
    if finished.is_dir() {
        return Ok(finished);
    }
    let staged = seeds.join(format!("{name}.git.partial"));
    // What a daemon that ended during a build left behind.
    match fs::remove_dir_all(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // Declared before the gits that write it, so that they are ended first.
    let _partial = Partial(staged.clone());
    // Without a template, so no hook or description of the host comes with it.
    let format = if commit.len() == SHA256_ID_CHARS {
        "sha256"
    } else {
        "sha1"
    };
    // Said, whatever `init.defaultObjectFormat` of the owner is.
    run(host_git(git)
        .args(["init", "--quiet", "--bare", "--template="])
        .arg(format!("--object-format={format}"))
        .arg(&staged))
    .await?;
    let mut pack = host_git(git);
    pack.arg("-C")
        .arg(repository)
        .args(["pack-objects", "--revs", "--stdout", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut pack = pack.spawn()?;
    let mut index = host_git(git);
    // A bare repository is named as one, which `safe.bareRepository=explicit`
    // requires.
    index
        .arg("--git-dir")
        .arg(&staged)
        .args(["index-pack", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut index = index.spawn()?;
    let (Some(mut wanted), Some(mut packed), Some(mut received)) =
        (pack.stdin.take(), pack.stdout.take(), index.stdin.take())
    else {
        return Err(io::Error::other("git was started without its pipes"));
    };
    let mut revisions = format!("{commit}\n");
    if let Some(extra) = extra {
        revisions.push_str(extra);
        revisions.push('\n');
    }
    // Read beside the copy: a git that fills its error pipe would wait for a
    // reader for ever.
    let pack_said = tokio::spawn(said(pack.stderr.take()));
    let index_said = tokio::spawn(said(index.stderr.take()));
    tokio::io::AsyncWriteExt::write_all(&mut wanted, revisions.as_bytes()).await?;
    drop(wanted);
    let copied = tokio::io::copy(&mut packed, &mut received).await;
    drop((packed, received));
    ended(&mut pack, pack_said, &mut index, index_said, copied).await?;
    if !boundary.is_empty() {
        let mut held = String::new();
        // Only what the seed has: the source can be cut elsewhere too.
        for cut in &boundary {
            let present = host_git(git)
                .arg("--git-dir")
                .arg(&staged)
                .args(["cat-file", "-e", cut])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await?;
            if present.success() {
                held.push_str(cut);
                held.push('\n');
            }
        }
        fs::write(staged.join(SHALLOW), held)?;
    }
    run(host_git(git)
        .arg("--git-dir")
        .arg(&staged)
        .args(["update-ref", SEED_REF, commit]))
    .await?;
    if let Some(extra) = extra {
        run(host_git(git)
            .arg("--git-dir")
            .arg(&staged)
            .args(["update-ref", EXTRA_REF, extra]))
        .await?;
    }
    fs::rename(&staged, &finished)?;
    Ok(finished)
}

/// A seed being built. It goes with its build, however that ends: one that
/// failed or was abandoned keeps no room. A finished seed has another name.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        match fs::remove_dir_all(&self.0) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                tracing::warn!(seed = %self.0.display(), %error, "a partial seed is kept");
            }
            _ => {}
        }
    }
}

/// Waits for the two gits that copied a history, and gives the error of the
/// one that failed first.
async fn ended(
    pack: &mut Child,
    pack_said: JoinHandle<Vec<u8>>,
    index: &mut Child,
    index_said: JoinHandle<Vec<u8>>,
    copied: io::Result<u64>,
) -> io::Result<()> {
    let mut ends = [
        (pack.wait().await?, "pack-objects", pack_said),
        (index.wait().await?, "index-pack", index_said),
    ];
    // A broken pipe says that `index-pack` went away, and `pack-objects` ended
    // for that reason alone.
    if matches!(&copied, Err(error) if error.kind() == io::ErrorKind::BrokenPipe) {
        ends.reverse();
    }
    for (status, what, said) in ends {
        if !status.success() {
            let said = said.await.map_err(io::Error::other)?;
            return Err(failed_with(what, status, &said));
        }
    }
    copied?;
    Ok(())
}

/// Deletes the seeds under `seeds` that no instance record under `instances`
/// names. Nothing goes while a record cannot be read.
///
/// The caller keeps any instance from being prepared meanwhile.
pub(super) fn prune(seeds: &Path, instances: &Path) -> io::Result<()> {
    let mut named = HashSet::new();
    for instance in entries(instances)? {
        let record = match fs::read(instance.join("instance.json")) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let record: serde_json::Value = serde_json::from_slice(&record)?;
        let disks = record["plan"]["read_only_disks"]
            .as_array()
            .ok_or_else(|| io::Error::other("an instance record names no disks"))?;
        named.extend(
            disks
                .iter()
                .filter_map(|disk| disk["path"].as_str())
                .filter_map(|path| seed_of(Path::new(path))),
        );
    }
    for path in entries(seeds)? {
        if seed_of(&path).is_some_and(|seed| named.contains(&seed)) {
            continue;
        }
        if path.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// The commit a seed file or repository is of: its name up to the first dot.
fn seed_of(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    name.split('.').next().map(str::to_owned)
}

fn entries(directory: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(directory) {
        Ok(entries) => entries.map(|entry| Ok(entry?.path())).collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// The daemon's `git`, run without blocking and ended with its caller.
///
/// It fetches nothing: an object a partial clone does not hold is an error
/// here rather than a wait for a remote. It answers in English, as its
/// refusals are told apart by their text.
pub(super) fn host_git(git: &Path) -> Command {
    let mut command = Command::from(crate::git::command_of(git));
    command.kill_on_drop(true);
    command.env("GIT_NO_LAZY_FETCH", "1");
    command.env("LC_ALL", "C");
    command
}

/// What a git wrote to its error pipe, up to a bound.
async fn said(pipe: Option<tokio::process::ChildStderr>) -> Vec<u8> {
    let mut said = Vec::new();
    if let Some(mut pipe) = pipe {
        let mut buffer = [0; SAID_BYTES];
        while let Ok(read @ 1..) = pipe.read(&mut buffer).await {
            let room = SAID_BYTES.saturating_sub(said.len());
            said.extend_from_slice(&buffer[..read.min(room)]);
        }
    }
    said
}

fn failed_with(what: &str, status: std::process::ExitStatus, said: &[u8]) -> io::Error {
    io::Error::other(format!(
        "git {what} ended with {status}: {}",
        String::from_utf8_lossy(said).trim()
    ))
}

async fn run(command: &mut Command) -> io::Result<()> {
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
            "git ended with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}
