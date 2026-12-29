//! The host's part of an import: the jail around the importer, and what is
//! taken out of it.

// Rust guideline compliant 2026-12-23

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;

use super::{
    is_object_id, worker, Answer, GitProgram, Limits, Verdict, ANSWER, MAX_ANSWER_BYTES,
    MAX_LEFT_OUT, MAX_TEXT_BYTES,
};
use crate::artifact::io_error;
use crate::firecracker::HOST_ROOT;
use crate::host::{bubblewrap_could_not_jail, jail_refusal};
use crate::jail::{Access, Bubblewrap, Jail, JailKeeper, Mount, Network, RunningJail, Source};
use crate::SandboxError;

/// Where the jail shows this program.
const IMPORTER: &str = "/importer";
/// Pause between two looks at the jail.
const POLL: Duration = Duration::from_millis(20);
/// The exit status from which on the jail says that a signal ended it.
const SIGNALLED: i32 = 128;

/// One import: where everything lies on the host.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The `pohunek-sandbox` program, which is the importer inside the jail.
    pub program: &'a Path,
    /// The directory the guest's transfers are kept in.
    pub spool: &'a Path,
    /// A directory that does not exist, for the jail to write into.
    pub output: &'a Path,
    /// The bare repository of the seed.
    pub seed: &'a Path,
    /// Where the accepted packs go; on the file system of `output`.
    pub packs: &'a Path,
    /// The commit the session started from.
    pub base: &'a str,
    /// What the seed holds beside `base`.
    pub known: &'a [String],
    /// The git the jail runs.
    pub git: &'a GitProgram,
    /// How much the import may use: [`super::LIMITS`] outside tests.
    pub limits: Limits,
}

/// Imports what a guest exported.
///
/// The spool is left as it is: the caller removes it once it recorded the
/// outcome. A transfer the host takes nothing of is a [`Verdict::Refused`],
/// not an error; so is one that ends the jail by a limit or makes it answer
/// what cannot be believed, as it would do the same another time.
///
/// # Errors
///
/// Returns [`SandboxError`] when the jail cannot be run.
pub fn import(request: &Request<'_>) -> Result<Answer, SandboxError> {
    if !request.spool.is_dir() {
        return Ok(Answer {
            commits: Verdict::Absent,
            snapshot: Verdict::Absent,
            left_out: Vec::new(),
            left_out_omitted: 0,
            unexported_refs: false,
        });
    }
    let out = request.output;
    let failed = |source| io_error(out, source);
    remove_tree(out).map_err(failed)?;
    DirBuilder::new().mode(0o700).create(out).map_err(failed)?;
    let outcome = run_importer(request).and_then(|ended| match ended {
        Some(reason) => Ok(refused(reason)),
        None => take(out, request.packs, &request.limits),
    });
    // What was not taken is of no use, whatever happened.
    let removed = remove_tree(out).map_err(failed);
    let answer = outcome?;
    removed?;
    Ok(answer)
}

/// The answer for an export of which nothing is taken.
fn refused(mut reason: String) -> Answer {
    reason.truncate(reason.floor_char_boundary(MAX_TEXT_BYTES));
    Answer {
        commits: Verdict::Refused { reason },
        snapshot: Verdict::Absent,
        left_out: Vec::new(),
        left_out_omitted: 0,
        unexported_refs: false,
    }
}

/// Runs the jail. Returns why when a limit ended it.
fn run_importer(request: &Request<'_>) -> Result<Option<String>, SandboxError> {
    let bubblewrap = Bubblewrap::discover().map_err(|error| SandboxError::Unavailable {
        what: error.to_string(),
        remedy: "Install bubblewrap 0.9 or newer".to_owned(),
    })?;
    let shown = |host: &Path, inside: &str, access| Mount {
        source: Source::Path(host.to_path_buf()),
        inside: inside.into(),
        access,
    };
    let mut mounts = request.git.mounts();
    mounts.extend([
        shown(request.program, IMPORTER, Access::ReadOnly),
        shown(request.spool, worker::SPOOL, Access::ReadOnly),
        shown(request.seed, worker::SEED, Access::ReadOnly),
        shown(request.output, worker::OUT, Access::ReadWrite),
    ]);
    let limits = serde_json::to_string(&request.limits)
        .map_err(|error| io_error(request.output, error.into()))?;
    let mut args: Vec<OsString> = vec![
        "import".into(),
        "--base".into(),
        request.base.into(),
        "--git".into(),
        request.git.path().into(),
        "--limits".into(),
        limits.into(),
    ];
    for commit in request.known {
        args.extend(["--known".into(), commit.into()]);
    }
    let jail = Jail {
        network: Network::Isolated,
        mounts,
        program: IMPORTER.into(),
        args,
        keep_open: None,
        env: Vec::new(),
    };
    let run = |source: io::Error| io_error(request.output, source);
    let mut command = jail
        .command(&bubblewrap)
        .map_err(|error| run(io::Error::other(error.to_string())))?;
    command.stderr(Stdio::piped());
    // The jail ends with this thread, at the latest.
    let keeper = JailKeeper::new().map_err(run)?;
    let mut importer = keeper.spawn(command).map_err(run)?;
    finish(
        &mut importer,
        Duration::from_secs(request.limits.wall_seconds),
        request.output,
    )
}

/// Waits for the jail, killing it after `patience`. Returns why when the time
/// or another limit ended it.
fn finish(
    jail: &mut RunningJail,
    patience: Duration,
    output: &Path,
) -> Result<Option<String>, SandboxError> {
    let failed = |source| io_error(output, source);
    let deadline = Instant::now() + patience;
    let status = loop {
        if let Some(status) = jail.try_wait().map_err(failed)? {
            break status;
        }
        if Instant::now() >= deadline {
            jail.kill().map_err(failed)?;
            jail.wait().map_err(failed)?;
            return Ok(Some("the import took too long".to_owned()));
        }
        thread::sleep(POLL);
    };
    if status.success() {
        return Ok(None);
    }
    let mut said = String::new();
    if let Some(stderr) = jail.take_stderr() {
        stderr
            .take(MAX_TEXT_BYTES as u64)
            .read_to_string(&mut said)
            .map_err(failed)?;
    }
    if bubblewrap_could_not_jail(&said) {
        let (what, remedy) = jail_refusal(
            Path::new(HOST_ROOT),
            &said.trim().escape_debug().to_string(),
        );
        return Err(SandboxError::Unavailable { what, remedy });
    }
    let ended = format!(
        "the import jail ended with {status}: {}",
        said.trim().escape_debug()
    );
    if status.code().is_none_or(|code| code > SIGNALLED) {
        return Ok(Some(ended));
    }
    Err(failed(io::Error::other(ended)))
}

/// Reads the answer in `out` and moves the packs it names into `packs`.
///
/// The jail held what a guest wrote, so nothing here is believed: the answer
/// is bounded and its names are checked, and only regular files of the
/// expected names move.
fn take(out: &Path, packs: &Path, limits: &Limits) -> Result<Answer, SandboxError> {
    let path = out.join(ANSWER);
    let unbelievable = |what: &str| {
        Ok(refused(format!(
            "the answer of the import cannot be believed: {what}"
        )))
    };
    let file = regular(&path).map_err(|source| io_error(&path, source))?;
    let mut text = Vec::new();
    file.take(MAX_ANSWER_BYTES + 1)
        .read_to_end(&mut text)
        .map_err(|source| io_error(&path, source))?;
    if u64::try_from(text.len()).map_or(true, |length| length > MAX_ANSWER_BYTES) {
        return unbelievable("it is too long");
    }
    let answer: Answer = match serde_json::from_slice(&text) {
        Ok(answer) => answer,
        Err(error) => return unbelievable(&error.to_string()),
    };
    if answer.left_out.len() > MAX_LEFT_OUT
        || answer
            .left_out
            .iter()
            .any(|name| name.len() > MAX_TEXT_BYTES || !name.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return unbelievable("the left-out folders are not hex names");
    }
    let mut moves = Vec::new();
    for verdict in [&answer.commits, &answer.snapshot] {
        match verdict {
            Verdict::Accepted { tip, pack } => {
                let named = pack.strip_prefix("pack-").is_some_and(is_object_id);
                if !is_object_id(tip) || !named {
                    return unbelievable("an accepted pack is not named as one");
                }
                for extension in ["pack", "idx"] {
                    let name = format!("{pack}.{extension}");
                    let from = out.join(&name);
                    let size = regular(&from)
                        .and_then(|file| file.metadata())
                        .map_err(|source| io_error(&from, source))?
                        .len();
                    if size > limits.transfer_bytes {
                        return unbelievable("an accepted pack is too large");
                    }
                    moves.push((from, packs.join(name)));
                }
            }
            Verdict::Refused { reason } | Verdict::Failed { reason } => {
                if reason.len() > MAX_TEXT_BYTES {
                    return unbelievable("a reason is too long");
                }
            }
            Verdict::Absent | Verdict::Unchanged => {}
        }
    }
    for (from, to) in moves {
        fs::rename(&from, &to).map_err(|source| io_error(&to, source))?;
    }
    Ok(answer)
}

/// Opens `path` if it is a regular file, and not one reached through a link.
fn regular(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
