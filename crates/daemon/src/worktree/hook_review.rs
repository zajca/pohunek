//! The hook scripts a commit holds.
//!
//! A commit's scripts are read from the object database, with no checkout and
//! no git program of the repository: `cat-file` applies no filter, textconv or
//! hook. Whether objects missing from a partial clone are fetched is the
//! reader's [`LazyFetch`].

// Rust guideline compliant 2026-06-26

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pohunek_service_config::repo_hooks::{self, Script, Unusable, MAX_SCRIPT_BYTES};
use protocol::RepoHookKind;

use super::git_output::capture_with_input;
use super::RepoHookLayer;
use crate::runtime::SearchPath;

/// Every path of a tree that can hold a hook script, with its event.
pub(crate) fn hook_places() -> impl Iterator<Item = (RepoHookKind, String)> {
    RepoHookKind::ALL
        .into_iter()
        .map(|event| (event, format!(".pohunek/hooks/{}", event.as_str())))
        .chain(std::iter::once((
            RepoHookKind::PostCreate,
            ".pohunek/setup".to_owned(),
        )))
}

/// Whether a read may fetch the objects a partial clone does not hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LazyFetch {
    /// A missing object reads as absent; nothing goes to the network.
    Never,
    /// Git fetches it, as it would for a checkout.
    Allow,
}

/// Objects asked for in one `cat-file` call.
///
/// The names of a batch are written to git before its output is read, so they
/// have to fit the smallest pipe buffer (16 KiB on macOS); it also keeps the
/// contents of a batch below the capture cap.
const BATCH_OBJECTS: usize = 32;

/// Runs git in one repository against one deadline.
#[derive(Debug, Clone)]
pub(crate) struct RepositoryReader {
    repository: PathBuf,
    search_path: SearchPath,
    deadline: Instant,
    lazy_fetch: LazyFetch,
}

/// One object a name resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Object {
    /// Nothing has the name.
    Missing,
    /// A link the object database cannot follow: out of the tree, or a loop.
    BrokenLink,
    /// The object, followed through the links of its tree.
    Found {
        id: String,
        kind: String,
        size: usize,
    },
}

impl RepositoryReader {
    /// A reader of `repository` whose commands all end by `deadline`.
    pub(crate) fn new(
        repository: &Path,
        search_path: &SearchPath,
        deadline: Instant,
        lazy_fetch: LazyFetch,
    ) -> Self {
        Self {
            repository: repository.to_path_buf(),
            search_path: search_path.clone(),
            deadline,
            lazy_fetch,
        }
    }

    /// The raw stdout of `git -C <repository> <args>`, fed `input`.
    ///
    /// # Errors
    ///
    /// The command cannot start, fails, overflows the capture, or the deadline
    /// passed.
    pub(crate) fn run<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining == Duration::ZERO {
            return Err("the time to read the repository has passed".to_owned());
        }
        let mut command = crate::git::command(&self.search_path)?;
        command
            .args(RepoHookLayer::Skip.git_options())
            .arg("-C")
            .arg(&self.repository)
            .args(args);
        if self.lazy_fetch == LazyFetch::Never {
            command.env("GIT_NO_LAZY_FETCH", "1");
        }
        if input.is_none() {
            command.stdin(std::process::Stdio::null());
        }
        let captured = capture_with_input(command, remaining, || {}, input)?;
        if captured.cap_exceeded {
            return Err("git printed more than the capture holds".to_owned());
        }
        if !captured.output.status.success() {
            return Err(super::output_failure_message(&captured.output));
        }
        Ok(captured.output.stdout)
    }

    /// What each of `names` (at most [`BATCH_OBJECTS`] per git call) resolves
    /// to, in order. A name holds no newline.
    pub(crate) fn objects(&self, names: &[String]) -> Result<Vec<Object>, String> {
        let mut objects = Vec::with_capacity(names.len());
        for batch in names.chunks(BATCH_OBJECTS) {
            let output = self.run(
                &["cat-file", "--batch-check", "--follow-symlinks"],
                Some(&lines(batch)),
            )?;
            objects.extend(parse_checks(&output, batch.len())?);
        }
        Ok(objects)
    }

    /// Like [`Self::objects`], ignoring replacement refs and not following
    /// symlinks.
    pub(crate) fn objects_no_replace(&self, names: &[String]) -> Result<Vec<Object>, String> {
        let mut objects = Vec::with_capacity(names.len());
        for batch in names.chunks(BATCH_OBJECTS) {
            let output = self.run(
                &["--no-replace-objects", "cat-file", "--batch-check"],
                Some(&lines(batch)),
            )?;
            objects.extend(parse_checks(&output, batch.len())?);
        }
        Ok(objects)
    }

    /// Reads the raw bytes of each object id in `ids` (at most
    /// [`BATCH_OBJECTS`] per git call), ignoring replacement refs.
    pub(crate) fn contents_no_replace(
        &self,
        ids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<u8>>, String> {
        let mut contents = std::collections::HashMap::with_capacity(ids.len());
        for batch in ids.chunks(BATCH_OBJECTS) {
            let output = self.run(
                &["--no-replace-objects", "cat-file", "--batch"],
                Some(&lines(batch)),
            )?;
            contents.extend(parse_contents(&output, batch.len())?);
        }
        Ok(contents)
    }

    /// The hook script of every event `revision` holds, each with the path it
    /// was read from. `post-create` is the legacy setup script when the hook
    /// directory has none.
    pub(crate) fn commit_scripts(
        &self,
        revision: &str,
    ) -> Result<Vec<(RepoHookKind, String, Script)>, String> {
        let places: Vec<(RepoHookKind, String)> = hook_places().collect();
        let named: Vec<(String, String)> = places
            .iter()
            .map(|(_, path)| (revision.to_owned(), path.clone()))
            .collect();
        let scripts = self.scripts(&named)?;
        let mut found: Vec<(RepoHookKind, String, Script)> = Vec::new();
        for ((event, path), script) in places.into_iter().zip(scripts) {
            let taken = found.iter().any(|(kept, _, _)| *kept == event);
            if script != Script::Absent && !taken {
                found.push((event, path, script));
            }
        }
        Ok(found)
    }

    /// The script each of `places` holds, in order; a place is a revision and a
    /// path of its tree. The limits are the file reader's.
    pub(crate) fn scripts(&self, places: &[(String, String)]) -> Result<Vec<Script>, String> {
        let names: Vec<String> = places
            .iter()
            .map(|(revision, path)| format!("{revision}:{path}"))
            .collect();
        let objects = self.objects(&names)?;
        let mut wanted: Vec<String> = objects
            .iter()
            .filter_map(|object| match object {
                Object::Found { id, kind, size } if kind == "blob" && *size <= MAX_SCRIPT_BYTES => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        wanted.sort();
        wanted.dedup();
        let mut contents = std::collections::HashMap::new();
        for batch in wanted.chunks(BATCH_OBJECTS) {
            let output = self.run(&["cat-file", "--batch"], Some(&lines(batch)))?;
            contents.extend(parse_contents(&output, batch.len())?);
        }
        places
            .iter()
            .zip(objects)
            .map(|((_, path), object)| {
                let path = PathBuf::from(path);
                Ok(match object {
                    Object::Missing => Script::Absent,
                    Object::BrokenLink => Script::Unusable {
                        path,
                        reason: Unusable::Unreadable(std::io::ErrorKind::Unsupported),
                    },
                    // A directory or a submodule is no script.
                    Object::Found { kind, .. } if kind != "blob" => Script::Absent,
                    Object::Found { size, .. } if size > MAX_SCRIPT_BYTES => Script::Unusable {
                        path,
                        reason: Unusable::TooLarge,
                    },
                    Object::Found { id, .. } => {
                        let bytes = contents
                            .get(&id)
                            .ok_or_else(|| format!("git did not print the object {id}"))?;
                        repo_hooks::classify(path, bytes.clone())
                    }
                })
            })
            .collect()
    }
}

/// `items`, one per line.
fn lines(items: &[String]) -> Vec<u8> {
    let mut input = Vec::new();
    for item in items {
        input.extend_from_slice(item.as_bytes());
        input.push(b'\n');
    }
    input
}

/// Splits the first line off `output`.
fn take_line(output: &[u8]) -> Result<(&str, &[u8]), String> {
    let end = output
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| "git printed an unfinished line".to_owned())?;
    let line = std::str::from_utf8(&output[..end])
        .map_err(|_not_utf8| "git printed a line that is not UTF-8".to_owned())?;
    Ok((line, &output[end + 1..]))
}

/// The `<id> <kind> <size>` of a header line.
fn parse_header(line: &str) -> Option<(&str, &str, usize)> {
    let mut words = line.split(' ');
    let header = (words.next()?, words.next()?, words.next()?.parse().ok()?);
    words.next().is_none().then_some(header)
}

/// Parses the output of `cat-file --batch-check --follow-symlinks` for `count`
/// names.
fn parse_checks(mut output: &[u8], count: usize) -> Result<Vec<Object>, String> {
    let mut objects = Vec::with_capacity(count);
    for _ in 0..count {
        let (line, rest) = take_line(output)?;
        output = rest;
        // An unresolved link is followed by its target or name: that many
        // bytes, which may hold a newline, and one newline more.
        let unresolved = ["symlink ", "dangling ", "loop ", "notdir "]
            .into_iter()
            .find_map(|prefix| {
                let length = line.strip_prefix(prefix)?.parse::<usize>().ok()?;
                Some((prefix, length))
            });
        if let Some((prefix, length)) = unresolved {
            output = output
                .get(length.saturating_add(1)..)
                .ok_or_else(|| "git printed a truncated link".to_owned())?;
            objects.push(match prefix {
                // The file reader finds nothing behind these either.
                "dangling " | "notdir " => Object::Missing,
                _ => Object::BrokenLink,
            });
        } else if line.ends_with(" missing") {
            objects.push(Object::Missing);
        } else {
            let (id, kind, size) = parse_header(line)
                .ok_or_else(|| "git printed an unknown object line".to_owned())?;
            objects.push(Object::Found {
                id: id.to_owned(),
                kind: kind.to_owned(),
                size,
            });
        }
    }
    Ok(objects)
}

/// Parses the output of `cat-file --batch` for `count` object ids.
fn parse_contents(mut output: &[u8], count: usize) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut contents = Vec::with_capacity(count);
    for _ in 0..count {
        let (line, rest) = take_line(output)?;
        let (id, _, size) =
            parse_header(line).ok_or_else(|| "git printed an unknown object line".to_owned())?;
        let bytes = rest
            .get(..size)
            .ok_or_else(|| "git printed a truncated object".to_owned())?;
        contents.push((id.to_owned(), bytes.to_vec()));
        // A newline follows the content.
        output = rest
            .get(size + 1..)
            .ok_or_else(|| "git printed a truncated object".to_owned())?;
    }
    Ok(contents)
}
