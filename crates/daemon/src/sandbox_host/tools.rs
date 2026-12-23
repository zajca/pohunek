//! The tool folders a session sees: the known ones of the owner's home and the
//! ones the owner adds.
//!
//! The include list is what protects: nothing outside it is read. Exact paths
//! that hold credentials are left out of it as a second check. Links are copied
//! as links and never followed, so nothing outside a listed folder comes in
//! through one.

// Rust guideline compliant 2026-12-23

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use pohunek_sandbox::firecracker::Images;
use pohunek_sandbox::host_command::{Action, Reply};
use pohunek_sandbox::tools::{ToolDisk, ToolFolders, MAX_TOOL_FOLDERS};
use protocol::ProtocolError;
use sha2::{Digest as _, Sha256};

use super::{create_private_directory, unavailable, SandboxHost, Work};

/// What the last build of tool disks left out, in their directory.
const NOTES: &str = "left-out.json";
/// Directory of the tool disks, under the sandbox directory.
const TOOLS: &str = "tools";
/// Files of a project that pin its toolchain, in the order rustup reads them.
const PIN_FILES: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];

/// Largest one disk's files may be; a larger tool is left out and named.
const MAX_TOOL_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// How much of a file is copied between two looks at the deadline.
const COPY_CHUNK_BYTES: u64 = 8 * MIB;
/// Room left free beyond what a tool disk takes.
const SPARE_BYTES: u64 = 1024 * MIB;
const MIB: u64 = 1024 * 1024;
/// Longest settings or alias file that is read to find a version.
const MAX_SETTING_BYTES: u64 = 64 * 1024;
/// Most left-out entries of one disk that are named.
const MAX_NAMED: usize = 8;

/// Folders of the home an added folder may not be, hold or lie in.
const SECRETS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".config/gh",
    ".netrc",
    ".git-credentials",
    ".claude",
    ".claude.json",
    ".codex",
    ".pi",
    ".gemini",
    ".cursor",
    ".cline",
    ".muse",
    ".config/muse",
    ".hermes",
    ".vibe",
    ".config/opencode",
    ".local/share/opencode",
    ".config/pohunek",
    ".local/share/pohunek",
    ".local/state/pohunek",
];

/// The places of the known tool folders that may hold a credential, below the
/// home: a file, or a folder with all in it. `*` stands for one component.
/// Whatever is at one of them stays out, also through `[sandbox] read`.
///
/// Exact places only: a pattern over names would also remove program files
/// such as `credentials.py`.
const EXCLUDED: &[&str] = &[
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".cargo/config.toml",
    ".cargo/config",
    // npm's global and per-version settings, where `npm login` keeps a token.
    ".nvm/versions/node/*/etc/npmrc",
    ".nvm/versions/node/*/.npmrc",
    ".bun/install/global/.npmrc",
    ".bun/install/global/bunfig.toml",
    ".bunfig.toml",
    ".local/share/uv/credentials",
    // A receipt repeats the index address of its install, with its password.
    ".local/share/uv/tools/*/uv-receipt.toml",
    ".config/mise",
    // mise lays one folder per tool and version: what Node's and npm's tools
    // have as their prefix, and uv and pipx put their environments into.
    ".local/share/mise/installs/*/*/etc/npmrc",
    ".local/share/mise/installs/*/*/.npmrc",
    ".local/share/mise/installs/*/*/*/uv-receipt.toml",
    ".local/share/mise/installs/*/*/venvs/*/pipx_metadata.json",
];

/// One disk to be built: folders of the host, and of each the entries that go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Source {
    /// Names the disk and what is said about it.
    name: &'static str,
    /// Each folder and its entries; no entry means nothing but what `added`
    /// puts there.
    folders: Vec<(PathBuf, Vec<PathBuf>)>,
    /// What of `[sandbox] read` goes into the folders.
    added: Vec<Added>,
    /// Directories of programs.
    bins: Vec<PathBuf>,
}

/// A folder of `[sandbox] read`, or a part of one, in a folder of a source. It
/// is judged alone: what cannot go leaves the rest of the disk as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Added {
    /// The place of its folder in the source.
    folder: usize,
    /// Below that folder; empty for the whole of it.
    entry: PathBuf,
    /// The folder as the owner is told of it.
    named: PathBuf,
}

/// When a build of a tool disk is given up.
#[derive(Debug, Clone, Copy)]
pub(super) struct Deadline {
    at: Instant,
    allowed: Duration,
}

impl Deadline {
    fn after(allowed: Duration) -> Self {
        Self {
            at: Instant::now() + allowed,
            allowed,
        }
    }

    fn check(self) -> io::Result<()> {
        if Instant::now() < self.at {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("it was not read within {} s", self.allowed.as_secs()),
        ))
    }
}

/// What a source holds now.
#[derive(Debug)]
pub(super) struct Scanned {
    pub(super) name: &'static str,
    pub(super) mounts: ToolFolders,
    /// Changes with every path, size, time and link target.
    pub(super) digest: String,
    pub(super) bytes: u64,
    /// Each folder's entries to copy, by the folder's place.
    entries: Vec<(usize, PathBuf)>,
    folders: Vec<PathBuf>,
}

/// The sources under `home`: the known tools that are there, with the
/// toolchain the project pins, and the folders of `read`.
///
/// # Errors
///
/// Returns the sentence that refuses a folder of `read`.
pub(super) fn sources(
    home: &Path,
    pinned: Option<&str>,
    read: &[PathBuf],
    private: &[PathBuf],
    notes: &mut Vec<String>,
) -> Result<Vec<Source>, String> {
    let mut found = Vec::new();
    found.extend(rust(home, pinned));
    found.extend(node(home));
    found.extend(plain(
        home,
        "bun",
        ".bun",
        &["bin", "install/global"],
        &["bin"],
    ));
    found.extend(uv(home));
    found.extend(plain(home, "mise", ".local/share/mise", &["installs"], &[]));
    let mut folders = Vec::new();
    for folder in read {
        match added_folder(home, private, folder)? {
            Some(folder) => folders.push(folder),
            // Not there on this host is no reason to start no session.
            None => notes.push(format!(
                "`[sandbox] read` names {}, which is not there",
                folder.display()
            )),
        }
    }
    if folders.len() > MAX_TOOL_FOLDERS {
        return Err(format!(
            "`[sandbox] read` names more than {MAX_TOOL_FOLDERS} folders"
        ));
    }
    add_folders(&mut found, folders, notes);
    Ok(found)
}

/// Puts the folders of `[sandbox] read` where the guest sees them.
///
/// Each path belongs to the deepest folder a disk mounts over it, so that no
/// mount hides what another one brought: a folder inside a tool's mount goes
/// into that tool's disk, and a tool's mount inside an added folder gets the
/// rest of that folder's part below it.
fn add_folders(found: &mut Vec<Source>, mut folders: Vec<PathBuf>, notes: &mut Vec<String>) {
    // An outer folder before an inner one.
    folders.sort();
    folders.dedup();
    let resolved = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_gone| path.to_path_buf());
    let tops: Vec<(usize, usize, PathBuf)> = found
        .iter()
        .enumerate()
        .flat_map(|(source, found)| {
            found
                .folders
                .iter()
                .enumerate()
                .map(move |(folder, (top, _))| (source, folder, resolved(top)))
        })
        .collect();
    let mut read = Source {
        name: "read",
        folders: Vec::new(),
        added: Vec::new(),
        bins: Vec::new(),
    };
    for folder in folders {
        let covered = found.iter().any(|source| {
            source.folders.iter().any(|(top, entries)| {
                entries
                    .iter()
                    .any(|entry| folder.starts_with(resolved(&top.join(entry))))
            })
        });
        if covered {
            notes.push(format!(
                "`[sandbox] read` names {}, which a tool folder covers already",
                folder.display()
            ));
            continue;
        }
        let holding = tops
            .iter()
            .filter(|(_, _, top)| folder.starts_with(top))
            .max_by_key(|(_, _, top)| top.components().count());
        if let Some((source, place, top)) = holding {
            let entry = folder.strip_prefix(top).map(Path::to_path_buf);
            found[*source].added.push(Added {
                folder: *place,
                entry: entry.unwrap_or_default(),
                named: folder.clone(),
            });
        } else {
            // Inside another added folder, it shares that folder's mount.
            let outer = read
                .folders
                .iter()
                .position(|(top, _)| folder.starts_with(top));
            let place = outer.unwrap_or_else(|| {
                read.folders.push((folder.clone(), Vec::new()));
                read.folders.len() - 1
            });
            let entry = folder
                .strip_prefix(&read.folders[place].0)
                .map(Path::to_path_buf);
            read.added.push(Added {
                folder: place,
                entry: entry.unwrap_or_default(),
                named: folder.clone(),
            });
        }
        // Tool mounts inside the folder hide what its own mount has there.
        for (source, place, top) in &tops {
            if top.starts_with(&folder) && *top != folder {
                found[*source].added.push(Added {
                    folder: *place,
                    entry: PathBuf::new(),
                    named: folder.clone(),
                });
            }
        }
    }
    if !read.added.is_empty() {
        // Mounted first: a later mount lies on an earlier one.
        found.insert(0, read);
    }
}

/// The folder `[sandbox] read` names, resolved, unless it holds or lies in one
/// of the owner's secrets. `None` for one that is not there.
fn added_folder(
    home: &Path,
    private: &[PathBuf],
    folder: &Path,
) -> Result<Option<PathBuf>, String> {
    let resolved = match fs::canonicalize(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        resolved => resolved.map_err(|error| {
            format!(
                "`[sandbox] read` names {}, which cannot be read: {error}",
                folder.display()
            )
        })?,
    };
    if !resolved.is_dir() {
        return Err(format!(
            "`[sandbox] read` names {}, which is no folder",
            folder.display()
        ));
    }
    let home = fs::canonicalize(home).unwrap_or_else(|_missing| home.to_path_buf());
    let secrets = SECRETS
        .iter()
        .map(|name| home.join(name))
        .chain(private.iter().cloned())
        .chain(moved_secrets());
    let secret = secrets.into_iter().find(|secret| {
        let secret = fs::canonicalize(secret).unwrap_or_else(|_missing| secret.clone());
        resolved.starts_with(&secret) || secret.starts_with(&resolved)
    });
    match secret {
        Some(secret) => Err(format!(
            "`[sandbox] read` names {}, which is, holds or lies in {}",
            folder.display(),
            secret.display()
        )),
        None => Ok(Some(resolved)),
    }
}

/// Where the environment moves agent homes and Pohunek's folders.
fn moved_secrets() -> Vec<PathBuf> {
    let agents = [
        std::env::var_os("CLAUDE_CONFIG_DIR"),
        std::env::var_os("CODEX_HOME"),
        std::env::var_os("PI_CODING_AGENT_DIR"),
    ];
    let pohunek = [
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    ];
    agents
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .chain(
            pohunek
                .into_iter()
                .flatten()
                .map(|base| PathBuf::from(base).join("pohunek")),
        )
        .filter(|path| path.is_absolute())
        .collect()
}

/// A source of one folder of the home, with those of `entries` that are there.
fn plain(
    home: &Path,
    name: &'static str,
    folder: &str,
    entries: &[&str],
    bins: &[&str],
) -> Option<Source> {
    let top = home.join(folder);
    let entries: Vec<PathBuf> = entries
        .iter()
        .map(PathBuf::from)
        .filter(|entry| is_directory(&top.join(entry)))
        .collect();
    if entries.is_empty() {
        return None;
    }
    let bins = bins.iter().map(|bin| top.join(bin)).collect();
    Some(Source {
        name,
        folders: vec![(top, entries)],
        added: Vec::new(),
        bins,
    })
}

/// The default toolchain and the one the project pins, and cargo's programs.
fn rust(home: &Path, pinned: Option<&str>) -> Option<Source> {
    let rustup = home.join(".rustup");
    let default = setting(&rustup.join("settings.toml")).and_then(|settings| {
        settings.lines().find_map(|line| {
            let value = line.trim().strip_prefix("default_toolchain")?;
            Some(
                value
                    .trim()
                    .strip_prefix('=')?
                    .trim()
                    .trim_matches('"')
                    .to_owned(),
            )
        })
    });
    let wanted: Vec<&str> = default.as_deref().into_iter().chain(pinned).collect();
    let mut toolchains: Vec<PathBuf> = children(&rustup.join("toolchains"))
        .into_iter()
        .filter(|name| {
            wanted.iter().any(|wanted| {
                name == wanted
                    // A target triple follows, not a date.
                    || name
                        .strip_prefix(wanted)
                        .and_then(|rest| rest.strip_prefix('-'))
                        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()))
            })
        })
        .map(|name| Path::new("toolchains").join(name))
        .collect();
    let cargo = home.join(".cargo");
    let mut folders = Vec::new();
    let mut bins = Vec::new();
    if !toolchains.is_empty() {
        toolchains.push(PathBuf::from("settings.toml"));
        folders.push((rustup, toolchains));
    }
    if is_directory(&cargo.join("bin")) {
        bins.push(cargo.join("bin"));
        folders.push((cargo, vec![PathBuf::from("bin")]));
    }
    (!folders.is_empty()).then_some(Source {
        name: "rust",
        folders,
        added: Vec::new(),
        bins,
    })
}

/// The default version of nvm's Node: the newest one its alias names.
fn node(home: &Path) -> Option<Source> {
    let nvm = home.join(".nvm");
    let alias = setting(&nvm.join("alias/default")).unwrap_or_default();
    let alias = alias.trim().trim_start_matches('v');
    let versions = children(&nvm.join("versions/node"));
    let number = |name: &String| -> Vec<u64> {
        name.trim_start_matches('v')
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    let named = |name: &&String| {
        let rest = name.trim_start_matches('v').strip_prefix(alias);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    let version = versions
        .iter()
        .filter(named)
        .max_by_key(|name| number(name))
        // An alias such as `node` or `lts/*` names no number.
        .or_else(|| versions.iter().max_by_key(|name| number(name)))?;
    let entry = Path::new("versions/node").join(version);
    Some(Source {
        name: "node",
        bins: vec![nvm.join(&entry).join("bin")],
        folders: vec![(nvm, vec![entry])],
        added: Vec::new(),
    })
}

/// uv's interpreters and tools, and of `.local/bin` the links that lead there
/// and uv's own two programs.
fn uv(home: &Path) -> Option<Source> {
    let bin = home.join(".local/bin");
    let uv = home.join(".local/share/uv");
    // The standalone installer puts the programs there as files.
    let own = |name: &str| {
        matches!(name, "uv" | "uvx")
            && fs::symlink_metadata(bin.join(name)).is_ok_and(|file| {
                file.is_file() && file.uid() == rustix::process::geteuid().as_raw()
            })
    };
    let entries: Vec<PathBuf> = children(&bin)
        .into_iter()
        .filter(|name| {
            own(name)
                || fs::read_link(bin.join(name))
                    .is_ok_and(|target| bin.join(target).starts_with(&uv))
        })
        .map(PathBuf::from)
        .collect();
    let mut source = plain(home, "uv", ".local/share/uv", &["python", "tools"], &[]);
    if !entries.is_empty() {
        let source = source.get_or_insert_with(|| Source {
            name: "uv",
            folders: Vec::new(),
            added: Vec::new(),
            bins: Vec::new(),
        });
        source.bins.push(bin.clone());
        source.folders.push((bin, entries));
    }
    source
}

fn setting(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    (metadata.is_file() && metadata.len() <= MAX_SETTING_BYTES)
        .then(|| fs::read_to_string(path).ok())
        .flatten()
}

fn is_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// The names in `directory` that are text, sorted; none when there is none.
fn children(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// The places of [`EXCLUDED`] under `home`, each as it is named and, where a
/// folder on the way is a link, as it resolves.
fn excluded_places(home: &Path) -> Vec<PathBuf> {
    let resolved = fs::canonicalize(home).ok();
    let mut places = Vec::new();
    for pattern in EXCLUDED {
        for home in std::iter::once(home).chain(resolved.as_deref()) {
            let place = home.join(pattern);
            let fixed: PathBuf = place
                .components()
                .take_while(|part| part.as_os_str() != "*")
                .collect();
            // Where a link leads is kept out too: `[sandbox] read` can name
            // the target itself. The parent counts for a place that is not
            // there yet.
            for part in std::iter::once(fixed.as_path()).chain(fixed.parent()) {
                let real = fs::canonicalize(part).ok();
                let rest = place.strip_prefix(part).ok();
                if let (Some(real), Some(rest)) = (real, rest) {
                    places.push(if rest.as_os_str().is_empty() {
                        real
                    } else {
                        real.join(rest)
                    });
                }
            }
            places.push(place);
        }
    }
    places.sort();
    places.dedup();
    places
}

/// Whether `path` is one of `places` or lies in one.
fn excluded(places: &[PathBuf], path: &Path) -> bool {
    places.iter().any(|place| {
        let mut parts = path.components();
        place.components().all(|wanted| {
            parts
                .next()
                .is_some_and(|part| wanted.as_os_str() == "*" || wanted == part)
        })
    })
}

/// Walks `source` and says what it holds now. `notes` takes what is left out.
///
/// `None` when nothing of the disk is left.
pub(super) fn scan(
    home: &Path,
    source: &Source,
    deadline: Deadline,
    notes: &mut Vec<String>,
) -> Option<Scanned> {
    let mut walk = Walk {
        home,
        deadline,
        excluded: excluded_places(home),
        tops: source.folders.iter().map(|(top, _)| top.clone()).collect(),
        hash: Sha256::new(),
        bytes: 0,
        entries: Vec::new(),
        walked: HashSet::new(),
        left_out: Vec::new(),
    };
    for (top, _) in &source.folders {
        walk.hash.update(top.as_os_str().as_encoded_bytes());
        walk.hash.update([0]);
    }
    let tool = walk.judged(|walk| {
        for (index, (top, entries)) in source.folders.iter().enumerate() {
            for entry in entries {
                walk.visit(index, top, entry)?;
            }
        }
        Ok(())
    });
    let mut total = walk.bytes;
    let mut mounted = HashSet::new();
    match tool {
        Ok(()) => mounted.extend(
            source
                .folders
                .iter()
                .enumerate()
                .filter(|(_, (_, entries))| !entries.is_empty())
                .map(|(index, _)| index),
        ),
        Err(error) => notes.push(format!("{} is left out: {error}", source.name)),
    }
    for added in &source.added {
        let top = &source.folders[added.folder].0;
        // Each has the whole limit for itself.
        walk.bytes = 0;
        match walk.judged(|walk| walk.visit(added.folder, top, &added.entry)) {
            Ok(()) => {
                total = total.saturating_add(walk.bytes);
                mounted.insert(added.folder);
            }
            Err(error) => notes.push(format!(
                "`[sandbox] read` names {}, which is left out: {error}",
                added.named.display()
            )),
        }
    }
    if mounted.is_empty() {
        return None;
    }
    if !walk.left_out.is_empty() {
        let more = walk.left_out.len().saturating_sub(MAX_NAMED);
        walk.left_out.truncate(MAX_NAMED);
        let mut said = walk.left_out.join(", ");
        if more > 0 {
            said = format!("{said} and {more} more");
        }
        notes.push(format!("not in the sandbox, of {}: {said}", source.name));
    }
    // A folder of which nothing goes is not mounted: its overlay would hide
    // what the guest has there.
    let places: Vec<usize> = (0..source.folders.len())
        .filter(|index| mounted.contains(index))
        .collect();
    let folders: Vec<PathBuf> = places
        .iter()
        .map(|index| walk.tops[*index].clone())
        .collect();
    let entries = walk
        .entries
        .into_iter()
        .filter_map(|(folder, entry)| {
            let place = places.iter().position(|index| *index == folder)?;
            Some((place, entry))
        })
        .collect();
    let bins = source
        .bins
        .iter()
        .filter(|bin| folders.iter().any(|folder| bin.starts_with(folder)));
    let text = |path: &PathBuf| path.to_str().map(str::to_owned);
    Some(Scanned {
        name: source.name,
        mounts: ToolFolders {
            folders: folders.iter().filter_map(text).collect(),
            bins: bins.filter_map(text).collect(),
        },
        digest: walk
            .hash
            .finalize()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .concat(),
        bytes: total,
        entries,
        folders,
    })
}

struct Walk<'a> {
    home: &'a Path,
    deadline: Deadline,
    excluded: Vec<PathBuf>,
    tops: Vec<PathBuf>,
    hash: Sha256,
    bytes: u64,
    entries: Vec<(usize, PathBuf)>,
    /// What `entries` holds, so that nothing is taken twice.
    walked: HashSet<(usize, PathBuf)>,
    left_out: Vec<String>,
}

impl Walk<'_> {
    /// Runs `walk` and takes back all it recorded when it fails.
    fn judged(&mut self, walk: impl FnOnce(&mut Self) -> io::Result<()>) -> io::Result<()> {
        let (hash, entries, left_out) =
            (self.hash.clone(), self.entries.len(), self.left_out.len());
        let walked = walk(self);
        if walked.is_err() {
            self.hash = hash;
            for taken in self.entries.drain(entries..) {
                self.walked.remove(&taken);
            }
            self.left_out.truncate(left_out);
        }
        walked
    }

    fn visit(&mut self, folder: usize, top: &Path, entry: &Path) -> io::Result<()> {
        // An empty entry leaves a separator at the end, so that a tool's folder
        // that is a link is walked as the folder it leads to.
        let path = top.join(entry);
        if excluded(&self.excluded, &path) || self.walked.contains(&(folder, entry.to_path_buf())) {
            return Ok(());
        }
        let named =
            |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", path.display()));
        self.deadline.check().map_err(named)?;
        let metadata = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            metadata => metadata.map_err(named)?,
        };
        let kind = metadata.file_type();
        if kind.is_symlink() {
            let target = fs::read_link(&path).map_err(named)?;
            if self.leads_to_what_stays(&path, &target) {
                self.left_out.push(format!(
                    "{} (a link to {})",
                    path.display(),
                    target.display()
                ));
            }
            self.record(
                folder,
                entry,
                &metadata,
                target.as_os_str().as_encoded_bytes(),
            );
        } else if kind.is_file() {
            self.bytes = self.bytes.saturating_add(metadata.len());
            if self.bytes > MAX_TOOL_BYTES {
                return Err(io::Error::other(format!(
                    "it is above {MAX_TOOL_BYTES} bytes at {}",
                    path.display()
                )));
            }
            // A file the copy could not read would take the whole disk with it.
            fs::File::open(&path).map_err(named)?;
            self.record(folder, entry, &metadata, &[]);
        } else if kind.is_dir() {
            self.record(folder, entry, &metadata, &[]);
            let mut children = fs::read_dir(&path)
                .map_err(named)?
                .map(|child| Ok(child?.file_name()))
                .collect::<io::Result<Vec<_>>>()
                .map_err(named)?;
            children.sort();
            for child in children {
                self.visit(folder, top, &entry.join(child))?;
            }
        } else {
            self.left_out.push(format!("{} (no file)", path.display()));
        }
        Ok(())
    }

    /// Whether the link at `path` names something of the home that no listed
    /// folder holds, so it leads nowhere inside.
    fn leads_to_what_stays(&self, path: &Path, target: &Path) -> bool {
        let mut resolved = PathBuf::new();
        let joined = path.parent().unwrap_or(path).join(target);
        for part in joined.components() {
            match part {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::CurDir => {}
                part => resolved.push(part),
            }
        }
        resolved.starts_with(self.home) && !self.tops.iter().any(|top| resolved.starts_with(top))
    }

    fn record(&mut self, folder: usize, entry: &Path, metadata: &Metadata, target: &[u8]) {
        self.hash.update(folder.to_le_bytes());
        self.hash.update(entry.as_os_str().as_encoded_bytes());
        self.hash.update([0]);
        self.hash.update(metadata.mode().to_le_bytes());
        // A directory's time changes with files that are left out too.
        if !metadata.is_dir() {
            self.hash.update(metadata.len().to_le_bytes());
            self.hash.update(metadata.mtime().to_le_bytes());
            self.hash.update(metadata.mtime_nsec().to_le_bytes());
        }
        self.hash.update(target);
        self.hash.update([0]);
        self.walked.insert((folder, entry.to_path_buf()));
        self.entries.push((folder, entry.to_path_buf()));
    }
}

/// Copies what `scanned` found into `staged`, folder `i` into its directory
/// `i`, keeping modes and links.
///
/// # Errors
///
/// Returns the error of a file that cannot be copied.
pub(super) fn stage(scanned: &Scanned, staged: &Path, deadline: Deadline) -> io::Result<()> {
    fs::create_dir_all(staged)?;
    for (index, top) in scanned.folders.iter().enumerate() {
        let into = staged.join(index.to_string());
        fs::create_dir(&into)?;
        for (_, entry) in scanned
            .entries
            .iter()
            .filter(|(folder, _)| *folder == index)
        {
            if entry.as_os_str().is_empty() {
                continue;
            }
            let (from, to) = (top.join(entry), into.join(entry));
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            let metadata = fs::symlink_metadata(&from)?;
            if metadata.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            } else if metadata.is_dir() {
                fs::create_dir_all(&to)?;
            } else {
                copy(&from, &to, &metadata, deadline)?;
            }
        }
    }
    Ok(())
}

/// [`fs::copy`] that stops at `deadline`.
fn copy(from: &Path, to: &Path, metadata: &Metadata, deadline: Deadline) -> io::Result<()> {
    let mut input = fs::File::open(from)?;
    let mut output = fs::File::create(to)?;
    loop {
        deadline.check()?;
        let copied = io::copy(
            &mut io::Read::take(&mut input, COPY_CHUNK_BYTES),
            &mut output,
        )?;
        if copied == 0 {
            break;
        }
    }
    output.set_permissions(metadata.permissions())
}

/// The channel a `rust-toolchain` file of a project pins, when it is one
/// component of a toolchain's name. A `path` of such a file is not read.
pub(super) fn pinned_channel(content: &str) -> Option<String> {
    let trimmed = content.trim();
    let channel = if trimmed.lines().count() == 1 && !trimmed.contains(['=', '[']) {
        Some(trimmed)
    } else {
        trimmed.lines().find_map(|line| {
            let value = line.trim().strip_prefix("channel")?;
            Some(
                value
                    .trim()
                    .strip_prefix('=')?
                    .trim()
                    .trim_matches(['"', '\'']),
            )
        })
    }?;
    (!channel.is_empty()
        && channel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && !channel.starts_with('.'))
    .then(|| channel.to_owned())
}

impl SandboxHost {
    /// Builds the disks of the known tools ahead of the first session, which
    /// then waits only for what changed. What is left out is said at a create.
    pub(super) async fn build_known_tools(&self, images: &Images) {
        let mut notes = Vec::new();
        if let Err(error) = self.tool_disks(images, None, &mut notes).await {
            tracing::warn!(error = %error.msg, "the tool disks are not built");
        }
        for note in notes {
            tracing::info!(note = %note.escape_debug(), "a tool folder is not in the sandbox");
        }
    }

    /// The sentence that refuses a folder of `[sandbox] read`, when one does.
    pub(super) fn refused_folder(&self) -> Option<String> {
        self.config.read.iter().find_map(|folder| {
            let private = std::slice::from_ref(&self.config.directory);
            added_folder(&self.config.home, private, folder).err()
        })
    }

    /// The tool disks of a session, built where the host has none of what the
    /// folders hold now. `notes` takes what is left out.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error for a folder of `[sandbox] read`
    /// that may not go inside.
    pub(super) async fn tool_disks(
        &self,
        images: &Images,
        pinned: Option<String>,
        notes: &mut Vec<String>,
    ) -> Result<Vec<ToolDisk>, ProtocolError> {
        let home = self.config.home.clone();
        let read = self.config.read.clone();
        let private = vec![self.config.directory.clone()];
        let allowed = self.config.build_deadline;
        let found = tokio::task::spawn_blocking(move || {
            let deadline = Deadline::after(allowed);
            let mut notes = Vec::new();
            let sources = sources(&home, pinned.as_deref(), &read, &private, &mut notes)?;
            let scanned: Vec<Scanned> = sources
                .iter()
                .filter_map(|source| scan(&home, source, deadline, &mut notes))
                .collect();
            Ok::<_, String>((scanned, notes))
        });
        // The walk looks at the deadline itself; this bounds a call into a
        // mount that does not answer, whose thread is left behind.
        let Ok(found) = tokio::time::timeout(allowed.saturating_mul(2), found).await else {
            notes.push(format!(
                "no tool is inside: the folders were not read within {} s",
                allowed.as_secs()
            ));
            return Ok(Vec::new());
        };
        let (scanned, left_out) = match found {
            Ok(Ok(found)) => found,
            Ok(Err(refusal)) => {
                return Err(unavailable(
                    &refusal,
                    "change `[sandbox] read` in the host configuration",
                ))
            }
            Err(error) => {
                return Err(unavailable(&error.to_string(), "run `pohunek doctor`"));
            }
        };
        notes.extend(left_out);
        let directory = self.config.directory.join(TOOLS);
        if let Err(error) = create_private_directory(&directory) {
            notes.push(format!("no tool is inside: {error}"));
            return Ok(Vec::new());
        }
        let mut disks = Vec::new();
        for scanned in scanned {
            let name = scanned.name;
            let folders = scanned.mounts.folders.join(", ");
            match self.tool_disk(images, &directory, scanned).await {
                Ok(disk) => disks.push(disk),
                Err(reason) => notes.push(format!("{name} ({folders}) is left out: {reason}")),
            }
        }
        keep_notes(&directory, notes);
        Ok(disks)
    }

    /// What of the owner's tools the last build left out.
    pub(super) fn left_out_tools(&self) -> Vec<String> {
        fs::read(self.config.directory.join(TOOLS).join(NOTES))
            .ok()
            .and_then(|notes| serde_json::from_slice(&notes).ok())
            .unwrap_or_default()
    }

    async fn tool_disk(
        &self,
        images: &Images,
        directory: &Path,
        scanned: Scanned,
    ) -> Result<ToolDisk, String> {
        let stem = format!("{}-{}", scanned.name, scanned.digest);
        let disk = directory.join(format!("{stem}.ext4"));
        let mounts = scanned.mounts.clone();
        if disk.is_file() {
            return Ok(ToolDisk { path: disk, mounts });
        }
        // The copy and the disk hold the files once each.
        let needed = scanned.bytes.saturating_mul(2).saturating_add(SPARE_BYTES);
        let free = free_bytes(directory).map_err(|error| error.to_string())?;
        if free < needed {
            return Err(format!(
                "its disk needs {} MiB and {} MiB are free",
                needed / MIB,
                free / MIB
            ));
        }
        let number = self.staged.fetch_add(1, Ordering::Relaxed);
        let staged = directory.join(format!("{stem}.tree-{number}"));
        let copied = staged.clone();
        let allowed = self.config.build_deadline;
        let copy = tokio::task::spawn_blocking(move || {
            remove_tree(&copied)?;
            stage(&scanned, &copied, Deadline::after(allowed))
        });
        tokio::time::timeout(allowed.saturating_mul(2), copy)
            .await
            .map_err(|_elapsed| format!("it was not copied within {} s", allowed.as_secs()))?
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("it cannot be copied: {error}"))?;
        let request = Action::Seed {
            repository: staged.clone(),
            disk: disk.clone(),
        };
        let built = self.ask(images, request).await;
        // The copy is of no use once the disk is written, or could not be.
        let removed = tokio::task::spawn_blocking(move || remove_tree(&staged)).await;
        if !matches!(removed, Ok(Ok(()))) {
            tracing::warn!(tool = %disk.display(), "the copy of a tool folder is kept");
        }
        match built.map_err(|error| error.msg)? {
            Reply::Done => Ok(ToolDisk { path: disk, mounts }),
            reply => Err(format!("its disk cannot be written: {reply:?}")),
        }
    }

    /// The toolchain the project pins at the commit `work` starts from.
    pub(super) async fn pinned_toolchain(&self, work: &Work) -> Option<String> {
        for name in PIN_FILES {
            let file = format!("{}:{name}", work.checkout.commit);
            let allowed = self.config.build_deadline;
            let size = git_blob(work, allowed, &["cat-file", "-s", &file]).await;
            let Some(size) = size.and_then(|size| size.trim().parse::<u64>().ok()) else {
                continue;
            };
            if size > MAX_SETTING_BYTES {
                return None;
            }
            return pinned_channel(&git_blob(work, allowed, &["cat-file", "blob", &file]).await?);
        }
        None
    }

    /// Deletes the tool disks no instance names, but for the newest of each
    /// tool, which the next session takes.
    pub(super) async fn prune_tools(&self) {
        let directory = self.config.directory.join(TOOLS);
        let instances = self.state_directory().join("instances");
        match tokio::task::spawn_blocking(move || prune(&directory, &instances)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(error = %error, "unused tool disks are kept"),
            Err(error) => tracing::warn!(error = %error, "unused tool disks are kept"),
        }
    }
}

/// What `git` prints of the repository of `work`, or nothing when it has none
/// to print.
async fn git_blob(work: &Work, allowed: Duration, arguments: &[&str]) -> Option<String> {
    let mut command = super::seed::host_git(&work.git);
    command.arg("-C").arg(&work.repository).args(arguments);
    let output = tokio::time::timeout(allowed, command.output())
        .await
        .ok()?
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

/// What the file system of `directory` has free for this user.
fn free_bytes(directory: &Path) -> io::Result<u64> {
    let space = rustix::fs::statvfs(directory)?;
    Ok(space.f_bavail.saturating_mul(space.f_frsize))
}

/// A note that cannot be kept is missing from `sandbox status` only.
fn keep_notes(directory: &Path, notes: &[String]) {
    let said: Vec<String> = notes
        .iter()
        .map(|note| note.escape_debug().to_string())
        .collect();
    let kept = serde_json::to_vec(&said)
        .map_err(io::Error::from)
        .and_then(|said| fs::write(directory.join(NOTES), said));
    if let Err(error) = kept {
        tracing::warn!(error = %error, "what the tool disks leave out is not kept");
    }
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Nothing goes while a record cannot be read.
fn prune(directory: &Path, instances: &Path) -> io::Result<()> {
    let mut named = HashSet::new();
    for instance in entries(instances)? {
        let record = match fs::read(instance.join("instance.json")) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let record: serde_json::Value = serde_json::from_slice(&record)?;
        let disks = record["plan"]["tool_disks"].as_array();
        named.extend(
            disks
                .into_iter()
                .flatten()
                .filter_map(|disk| disk["path"].as_str().map(PathBuf::from)),
        );
    }
    let mut newest: HashMap<String, (std::time::SystemTime, PathBuf)> = HashMap::new();
    for path in entries(directory)? {
        let Some(tool) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".ext4"))
            .and_then(|stem| stem.rsplit_once('-'))
            .map(|(tool, _)| tool.to_owned())
        else {
            continue;
        };
        let written = fs::metadata(&path)?.modified()?;
        if newest.get(&tool).is_none_or(|(at, _)| written > *at) {
            newest.insert(tool, (written, path));
        }
    }
    named.extend(newest.into_values().map(|(_, path)| path));
    for path in entries(directory)? {
        if named.contains(&path) || path.ends_with(NOTES) {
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

fn entries(directory: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(directory) {
        Ok(entries) => entries.map(|entry| Ok(entry?.path())).collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}
