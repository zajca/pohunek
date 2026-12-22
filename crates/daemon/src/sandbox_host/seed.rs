//! The seed of a checkout: a bare repository with the history of the base
//! commit only, kept by the host, and the disk image the guest reads it from.

// Rust guideline compliant 2026-12-22

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

/// The ref of a seed, so nothing in it is unreachable.
const SEED_REF: &str = "refs/heads/base";

/// The bare repository of the seed of `commit`, under `seeds`, built from
/// `repository` unless it is there.
///
/// Nothing of the source but the objects `commit` reaches goes in: no other
/// ref, no stash, no configuration, hook or remote.
pub(super) async fn repository(
    seeds: &Path,
    repository: &Path,
    commit: &str,
) -> io::Result<PathBuf> {
    let finished = seeds.join(format!("{commit}.git"));
    if finished.is_dir() {
        return Ok(finished);
    }
    let staged = seeds.join(format!("{commit}.git.partial"));
    match fs::remove_dir_all(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // Without a template, so no hook or description of the host comes with it.
    run(git()
        .args(["init", "--quiet", "--bare", "--template="])
        .arg(&staged))
    .await?;
    let mut pack = git();
    pack.arg("-C")
        .arg(repository)
        .args(["pack-objects", "--revs", "--stdout", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut pack = pack.spawn()?;
    let mut index = git();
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
    tokio::io::AsyncWriteExt::write_all(&mut wanted, format!("{commit}\n").as_bytes()).await?;
    drop(wanted);
    tokio::io::copy(&mut packed, &mut received).await?;
    drop(received);
    for (child, what) in [(&mut pack, "pack-objects"), (&mut index, "index-pack")] {
        let status = child.wait().await?;
        if !status.success() {
            return Err(io::Error::other(format!("git {what} ended with {status}")));
        }
    }
    run(git()
        .arg("-C")
        .arg(&staged)
        .args(["update-ref", SEED_REF, commit]))
    .await?;
    fs::rename(&staged, &finished)?;
    Ok(finished)
}

/// The host's git, without the variables that would point it elsewhere.
fn git() -> Command {
    let mut command = Command::new("git");
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_COMMON_DIR")
        .kill_on_drop(true);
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
