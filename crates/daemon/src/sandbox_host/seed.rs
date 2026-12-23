//! The seed of a checkout: a bare repository with the history of the base
//! commit only, kept by the host, and the disk image the guest reads it from.

// Rust guideline compliant 2026-12-22

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

/// The ref of a seed, so nothing in it is unreachable.
const SEED_REF: &str = "refs/heads/base";
/// The ref of the second history of a seed that has one.
const EXTRA_REF: &str = "refs/heads/extra";

/// The name of the seed of these commits, up to its extension.
pub(super) fn name_of(commit: &str, extra: Option<&str>) -> String {
    extra.map_or_else(|| commit.to_owned(), |extra| format!("{commit}-{extra}"))
}

/// The bare repository of the seed of `commit`, under `seeds`, built from
/// `repository` unless it is there.
///
/// Nothing of the source but the objects `commit` reaches goes in: no other
/// ref, no stash, no configuration, hook or remote.
pub(super) async fn repository(
    git: &Path,
    seeds: &Path,
    repository: &Path,
    commit: &str,
    extra: Option<&str>,
) -> io::Result<PathBuf> {
    let name = name_of(commit, extra);
    let finished = seeds.join(format!("{name}.git"));
    if finished.is_dir() {
        return Ok(finished);
    }
    let staged = seeds.join(format!("{name}.git.partial"));
    match fs::remove_dir_all(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // Without a template, so no hook or description of the host comes with it.
    run(host_git(git)
        .args(["init", "--quiet", "--bare", "--template="])
        .arg(&staged))
    .await?;
    let mut pack = host_git(git);
    pack.arg("-C")
        .arg(repository)
        .args(["pack-objects", "--revs", "--stdout", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut pack = pack.spawn()?;
    let mut index = host_git(git);
    index
        .arg("-C")
        .arg(&staged)
        .args(["index-pack", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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
    tokio::io::AsyncWriteExt::write_all(&mut wanted, revisions.as_bytes()).await?;
    drop(wanted);
    tokio::io::copy(&mut packed, &mut received).await?;
    drop(received);
    for (child, what) in [(&mut pack, "pack-objects"), (&mut index, "index-pack")] {
        let status = child.wait().await?;
        if !status.success() {
            return Err(io::Error::other(format!("git {what} ended with {status}")));
        }
    }
    run(host_git(git)
        .arg("-C")
        .arg(&staged)
        .args(["update-ref", SEED_REF, commit]))
    .await?;
    if let Some(extra) = extra {
        run(host_git(git)
            .arg("-C")
            .arg(&staged)
            .args(["update-ref", EXTRA_REF, extra]))
        .await?;
    }
    fs::rename(&staged, &finished)?;
    Ok(finished)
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
pub(super) fn host_git(git: &Path) -> Command {
    let mut command = Command::from(crate::git::command_of(git));
    command.kill_on_drop(true);
    command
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
