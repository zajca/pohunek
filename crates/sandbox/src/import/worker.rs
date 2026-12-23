//! The program of the import jail.
//!
//! It runs with the spool and the seed read-only and one empty output
//! directory, without a network. It limits itself before it reads anything
//! the guest wrote, and every git it starts inherits the limits.

// Rust guideline compliant 2026-12-23

use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::process::{setrlimit, Resource, Rlimit};

use super::{
    is_object_id, measure, Answer, Header, Limits, Verdict, ANSWER, COMMITS, LIMITS, SNAPSHOT,
};

/// Where the jail shows the transfers.
pub const SPOOL: &str = "/spool";
/// Where the jail shows the bare repository of the seed.
pub const SEED: &str = "/seed";
/// The one directory the jail can write.
pub const OUT: &str = "/out";
/// Where the jail's git is.
const GIT: &str = "/usr/bin/git";
/// Entry modes of a git tree.
const MODES: [&[u8]; 5] = [b"100644", b"100755", b"120000", b"160000", b"40000"];

/// Why a transfer is not taken.
struct Refusal(String);

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

/// Imports the transfers of `/spool` and writes the answer into `/out`.
/// `known` are commits the seed holds beside `base`.
///
/// # Errors
///
/// Returns an error when the jail cannot do its own work; a transfer the host
/// must not take is an answer, not an error.
pub fn run(base: &str, known: &[String]) -> io::Result<()> {
    limit(&LIMITS)?;
    if !is_object_id(base) || !known.iter().all(|id| is_object_id(id)) {
        return Err(io::Error::other("the base commit is no object id"));
    }
    let out = Path::new(OUT);
    let repository = out.join("work");
    create_repository(&repository, base.len())?;
    let mut excluded: Vec<String> = std::iter::once(base.to_owned())
        .chain(known.iter().cloned())
        .collect();
    let mut answer = Answer {
        commits: Verdict::Absent,
        snapshot: Verdict::Absent,
        left_out: Vec::new(),
        left_out_omitted: 0,
        unexported_refs: false,
    };
    let (commits, header) = transfer(&repository, COMMITS, base.len(), &excluded);
    let commits_tip = match &commits {
        Verdict::Accepted { tip, .. } => Some(tip.clone()),
        Verdict::Unchanged => Some(base.to_owned()),
        _ => None,
    };
    answer.commits = commits;
    answer.unexported_refs = header.is_some_and(|header| header.unexported_refs);
    // A snapshot stands on the commits, so it needs them.
    if let Some(head) = commits_tip {
        excluded.push(head.clone());
        let (snapshot, header) = transfer(&repository, SNAPSHOT, base.len(), &excluded);
        answer.snapshot = match &snapshot {
            Verdict::Accepted { tip, .. } if !stands_on(&repository, tip, &head)? => {
                Verdict::Refused {
                    reason: "the snapshot does not stand on the exported commits".to_owned(),
                }
            }
            _ => snapshot,
        };
        if let Some(header) = header {
            answer.left_out = header.left_out;
            answer.left_out_omitted = header.left_out_omitted;
        }
    }
    fs::write(out.join(ANSWER), serde_json::to_vec(&answer)?)
}

fn limit(limits: &Limits) -> io::Result<()> {
    let both = |value: u64| Rlimit {
        current: Some(value),
        maximum: Some(value),
    };
    setrlimit(Resource::As, both(limits.memory_bytes))?;
    setrlimit(Resource::Cpu, both(limits.processor_seconds))?;
    setrlimit(Resource::Fsize, both(limits.transfer_bytes))?;
    setrlimit(Resource::Core, both(0))?;
    Ok(())
}

/// A bare repository that sees the seed's objects and nothing else.
fn create_repository(at: &Path, id_length: usize) -> io::Result<()> {
    let format = if id_length == 64 { "sha256" } else { "sha1" };
    let status = git_command()
        .args(["init", "--quiet", "--bare", "--template="])
        .arg(format!("--object-format={format}"))
        .arg(at)
        .status()?;
    if !status.success() {
        return Err(io::Error::other("git cannot make the work repository"));
    }
    let info = at.join("objects/info");
    fs::create_dir_all(&info)?;
    fs::write(info.join("alternates"), format!("{SEED}/objects\n"))
}

/// Takes in the transfer `name`, and returns its header when it was readable.
fn transfer(
    repository: &Path,
    name: &str,
    id_length: usize,
    excluded: &[String],
) -> (Verdict, Option<Header>) {
    let path = Path::new(SPOOL).join(name);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (Verdict::Absent, None),
        Err(error) => {
            return (
                Verdict::Refused {
                    reason: error.to_string(),
                },
                None,
            )
        }
    };
    let mut reader = BufReader::new(file);
    let header = match Header::read(&mut reader) {
        Ok(header) => header,
        Err(error) => {
            return (
                Verdict::Refused {
                    reason: error.to_string(),
                },
                None,
            )
        }
    };
    let verdict = match (&header.tip, &header.failure) {
        (_, Some(reason)) => Verdict::Failed {
            reason: reason.clone(),
        },
        (None, None) => Verdict::Unchanged,
        (Some(tip), None) => match accept(repository, &path, &mut reader, tip, id_length, excluded)
        {
            Ok(pack) => Verdict::Accepted {
                tip: tip.clone(),
                pack,
            },
            Err(Refusal(reason)) => Verdict::Refused { reason },
        },
    };
    (verdict, Some(header))
}

/// Checks the pack that follows the header in `reader` and writes a new one of
/// what `tip` adds, whose name is returned.
fn accept(
    repository: &Path,
    path: &Path,
    reader: &mut BufReader<File>,
    tip: &str,
    id_length: usize,
    excluded: &[String],
) -> Result<String, Refusal> {
    if !is_object_id(tip) || tip.len() != id_length {
        return Err(Refusal("the tip is no object id".to_owned()));
    }
    if fs::metadata(path)?.len() > LIMITS.transfer_bytes {
        return Err(Refusal(format!(
            "more than {} bytes",
            LIMITS.transfer_bytes
        )));
    }
    // Measured before anything is unpacked.
    let start = std::io::Seek::stream_position(reader)?;
    measure::unpacked_bytes(reader, id_length / 2, &LIMITS)?;
    std::io::Seek::seek(reader, io::SeekFrom::Start(start))?;

    let mut index = git_command()
        .arg("--git-dir")
        .arg(repository)
        .args(["index-pack", "--strict", "--threads=1", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = index
        .stdin
        .take()
        .ok_or_else(|| Refusal("git was started without its input".to_owned()))?;
    let copied = io::copy(reader, &mut input);
    drop(input);
    let indexed = index.wait_with_output()?;
    if !indexed.status.success() {
        return Err(Refusal(format!(
            "git refuses the pack: {}",
            said(&indexed.stderr)
        )));
    }
    copied?;

    let kind = output(repository, &["cat-file", "-t", tip])?;
    if kind.trim_ascii() != b"commit" {
        return Err(Refusal("the tip is no commit".to_owned()));
    }
    let new = new_objects(repository, tip, excluded)?;
    check_trees(repository, &new)?;
    write_pack(repository, tip, excluded)
}

/// The objects `tip` reaches and no excluded commit does; every one of them,
/// and everything they name, must be there.
fn new_objects(repository: &Path, tip: &str, excluded: &[String]) -> Result<Vec<String>, Refusal> {
    let mut arguments = vec!["rev-list", "--objects", "--no-object-names", tip, "--not"];
    arguments.extend(excluded.iter().map(String::as_str));
    let listed = output(repository, &arguments)?;
    let ids: Vec<String> = String::from_utf8_lossy(&listed)
        .lines()
        .map(str::to_owned)
        .collect();
    if ids.len() > usize::try_from(LIMITS.objects).unwrap_or(usize::MAX) {
        return Err(Refusal(format!("more than {} objects", LIMITS.objects)));
    }
    Ok(ids)
}

/// Refuses the trees git takes but another system may misread.
fn check_trees(repository: &Path, objects: &[String]) -> Result<(), Refusal> {
    let mut batch = git_command()
        .arg("--git-dir")
        .arg(repository)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let (Some(mut wanted), Some(found)) = (batch.stdin.take(), batch.stdout.take()) else {
        return Err(Refusal("git was started without its pipes".to_owned()));
    };
    let mut found = BufReader::new(found);
    let id_bytes = objects.first().map_or(0, |id| id.len() / 2);
    for object in objects {
        writeln!(wanted, "{object}")?;
        wanted.flush()?;
        let mut line = String::new();
        found.read_line(&mut line)?;
        let mut words = line.split_whitespace().skip(1);
        let (kind, size) = (words.next(), words.next());
        let size: u64 = size
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| Refusal("an object is missing".to_owned()))?;
        // The body and the newline after it.
        let mut body = found.by_ref().take(size);
        if kind == Some("tree") {
            let mut tree = Vec::new();
            body.read_to_end(&mut tree)?;
            check_tree(&tree, id_bytes)?;
        } else {
            io::copy(&mut body, &mut io::sink())?;
        }
        found.read_exact(&mut [0])?;
    }
    drop(wanted);
    batch.wait()?;
    Ok(())
}

/// One raw tree: `<mode> <name>\0<id>` over and over.
fn check_tree(mut tree: &[u8], id_bytes: usize) -> Result<(), Refusal> {
    let malformed = || Refusal("a tree is malformed".to_owned());
    while !tree.is_empty() {
        let space = tree
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or_else(malformed)?;
        let (mode, rest) = tree.split_at(space);
        let rest = &rest[1..];
        let end = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(malformed)?;
        let name = &rest[..end];
        let quoted = || String::from_utf8_lossy(name).escape_debug().to_string();
        if !MODES.contains(&mode) {
            return Err(Refusal(format!(
                "\"{}\" has a mode that is none of git's",
                quoted()
            )));
        }
        if name.contains(&b'\\') {
            return Err(Refusal(format!("\"{}\" holds a backslash", quoted())));
        }
        if name.contains(&b'/')
            || matches!(name, b"" | b"." | b"..")
            || name.eq_ignore_ascii_case(b".git")
        {
            return Err(Refusal(format!("\"{}\" is no name of a file", quoted())));
        }
        tree = rest.get(end + 1 + id_bytes..).ok_or_else(malformed)?;
    }
    Ok(())
}

/// Writes a new pack of what `tip` adds into the output directory.
fn write_pack(repository: &Path, tip: &str, excluded: &[String]) -> Result<String, Refusal> {
    let mut pack = git_command()
        .arg("--git-dir")
        .arg(repository)
        .args(["pack-objects", "--revs", "--quiet", "--threads=1"])
        .arg(PathBuf::from(OUT).join("pack"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut wanted) = pack.stdin.take() {
        writeln!(wanted, "{tip}")?;
        for commit in excluded {
            writeln!(wanted, "^{commit}")?;
        }
    }
    let written = pack.wait_with_output()?;
    let name = String::from_utf8_lossy(written.stdout.trim_ascii()).into_owned();
    if !written.status.success() || !is_object_id(&name) {
        return Err(Refusal(format!(
            "git cannot write the accepted objects: {}",
            said(&written.stderr)
        )));
    }
    Ok(format!("pack-{name}"))
}

/// Whether the one parent of `commit` is `parent`.
fn stands_on(repository: &Path, commit: &str, parent: &str) -> io::Result<bool> {
    let parents = output(repository, &["rev-list", "--parents", "-n", "1", commit])
        .map_err(|Refusal(reason)| io::Error::other(reason))?;
    Ok(String::from_utf8_lossy(&parents)
        .split_whitespace()
        .eq([commit, parent]))
}

fn output(repository: &Path, arguments: &[&str]) -> Result<Vec<u8>, Refusal> {
    let output = git_command()
        .arg("--git-dir")
        .arg(repository)
        .args(arguments)
        .output()?;
    if !output.status.success() {
        return Err(Refusal(format!(
            "git {} fails: {}",
            arguments.first().unwrap_or(&""),
            said(&output.stderr)
        )));
    }
    Ok(output.stdout)
}

/// Git, with no configuration but its own repository's.
fn git_command() -> Command {
    let mut command = Command::new(GIT);
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("HOME", "/nonexistent");
    command
}

/// The last line a program wrote to say why, without control characters.
fn said(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.trim().lines().last().unwrap_or("it says nothing");
    line.chars()
        .take(200)
        .collect::<String>()
        .escape_debug()
        .to_string()
}
