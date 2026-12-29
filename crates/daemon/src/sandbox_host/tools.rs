//! The tool folders a session sees: the known ones of the owner's home and the
//! ones the owner adds.
//!
//! The include list is what protects: nothing outside it is read. Exact paths
//! that hold credentials are left out of it as a second check. Links are copied
//! as links and never followed, so nothing outside a listed folder comes in
//! through one.

// Rust guideline compliant 2026-12-23

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, FileType, Metadata};
use std::io;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pohunek_sandbox::firecracker::Images;
use pohunek_sandbox::host_command::{Action, Reply};
use pohunek_sandbox::tools::{ToolDisk, ToolFolders, MAX_TOOL_FOLDERS};
use protocol::{ErrorClass, ProtocolError, SANDBOX_AGENT_UNSUPPORTED_CODE};
use sha2::{Digest as _, Sha256};

use super::probe::PROBE;
use super::{create_private_directory, unavailable, Budget, SandboxHost, Work};
use crate::agent::host::{is_allowed_program_root, SandboxProgram, HOME_TOOL_ROOTS, PROGRAM_ROOTS};

/// What the last build of tool disks left out, in their directory.
pub(super) const NOTES: &str = "left-out.json";
/// Directory of the tool disks, under the sandbox directory.
pub(super) const TOOLS: &str = "tools";
/// Marks the tree a tool disk is written from, ahead of the process and the
/// number of its build.
const TREE: &str = ".tree-";
/// Files of a project that pin its toolchain, in the order rustup reads them.
const PIN_FILES: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];

/// Largest one disk's files may be; a larger tool is left out and named.
pub const MAX_TOOL_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// How much of a file is copied between two looks at the deadline.
const COPY_CHUNK_BYTES: u64 = 8 * MIB;
/// Room left free beyond what a tool disk takes.
pub const TOOL_SPARE_BYTES: u64 = 1024 * MIB;
const MIB: u64 = 1024 * 1024;
/// Longest settings or alias file that is read to find a version.
const MAX_SETTING_BYTES: u64 = 64 * 1024;
/// Most links followed on the way to a folder of `[sandbox] read`, as many as
/// Linux follows in one path.
const MAX_LINKS_ON_THE_WAY: usize = 40;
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
    // `pip config --site` writes into the prefix of an interpreter or an
    // environment, with the password of an index address.
    ".local/share/uv/python/*/pip.conf",
    ".local/share/uv/tools/*/pip.conf",
    ".local/share/mise/installs/*/*/pip.conf",
    ".local/share/mise/installs/*/*/*/pip.conf",
    ".local/share/mise/installs/*/*/venvs/*/pip.conf",
    // Not of a tool folder, and `[sandbox] read` can name the folder around.
    ".config/pip/pip.conf",
    ".pip/pip.conf",
    ".config/git/credentials",
];

/// Folders of [`EXCLUDED`] that hold a tool. An owner can keep one anywhere
/// and name it in `[sandbox] read`, and what moved it there may be known to a
/// shell alone: its places are left out below every folder of `read` too, but
/// for [`CARGO_SETTINGS`].
const TOOL_HOMES: &[&str] = &[
    ".cargo",
    ".nvm",
    ".bun",
    ".local/share/uv",
    ".local/share/uv/python",
    ".local/share/uv/tools",
    ".local/share/mise",
];

/// Settings of Cargo that may hold a token. A folder of any kind can hold a
/// file of such a name, so below a folder of `[sandbox] read` they are left out
/// only where it is a Cargo home, which [`CARGO_HOME_MARKS`] shows.
const CARGO_SETTINGS: &[&str] = &["config", "config.toml"];

/// What a folder holds that is a Cargo home; one of them is enough.
const CARGO_HOME_MARKS: &[&str] = &["registry", "bin/cargo"];

/// Names of the files agents keep their login in. An agent's home can lie
/// anywhere, moved by what only a shell knows, so below a folder of
/// `[sandbox] read` a file of such a name is left out wherever it is.
const LOGIN_FILES: &[&str] = &["auth.json", ".credentials.json", "oauth_creds.json"];
/// Names of common credential files left out wherever they appear inside a
/// `[sandbox] read` folder (even outside known tool homes).
const CREDENTIAL_FILES: &[&str] = &[".npmrc", ".netrc", ".pypirc", ".git-credentials"];
/// Relative paths of credential files left out wherever they appear inside a
/// `[sandbox] read` folder (including when `read` names their parent folder).
const CREDENTIAL_PATHS: &[&str] = &[".docker/config.json"];
/// Environment files left out of agent program disks so a credential beside an
/// install never enters a guest.
const ENV_FILE: &str = ".env";
const ENV_FILE_PREFIX: &str = ".env.";
/// One more, of which every file whose name starts with it is left out too:
/// its agent keeps dated copies beside it.
const COPIED_LOGIN_FILE: &str = ".claude.json";

/// The folders of the home the XDG variables move.
const XDG_ROOTS: &[(&str, &str)] = &[
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_DATA_HOME", ".local/share"),
    ("XDG_STATE_HOME", ".local/state"),
];

/// Variables that move a folder of [`EXCLUDED`], with the folder each moves.
/// The places below it are left out where it is moved to as well.
const MOVED: &[(&str, &str)] = &[
    ("CARGO_HOME", ".cargo"),
    ("NVM_DIR", ".nvm"),
    ("BUN_INSTALL", ".bun"),
    ("UV_CREDENTIALS_DIR", ".local/share/uv/credentials"),
    ("UV_PYTHON_INSTALL_DIR", ".local/share/uv/python"),
    ("UV_TOOL_DIR", ".local/share/uv/tools"),
    ("MISE_CONFIG_DIR", ".config/mise"),
    ("MISE_DATA_DIR", ".local/share/mise"),
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_DATA_HOME", ".local/share"),
];

/// The places no walk takes.
#[derive(Debug, Clone)]
struct Excluded {
    /// All of them.
    all: Arc<[PathBuf]>,
    /// Those below a folder of `[sandbox] read`, which are named when one is
    /// left out, as the file may be nothing secret there.
    below: Arc<[PathBuf]>,
}

/// What one folder of `[sandbox] read` is found to be.
#[derive(Debug)]
enum Found {
    /// Where it lies, and the places left out below it.
    Folder(PathBuf, Vec<PathBuf>),
    /// Not there on this host.
    Absent,
    /// The sentence that refuses it.
    Refused(String),
    /// It could not be looked at, with why.
    Failed(String),
    /// It was not looked at in time.
    Unanswered,
}

/// A built (or cached) agent program disk and the absolute path of its
/// executable inside the guest overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProgramDisk {
    pub(super) disk: ToolDisk,
    pub(super) exec: PathBuf,
}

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
    /// Whether this disk carries an agent program (applies credential and
    /// `.env` exclusions across the walk).
    program_walk: bool,
    /// Whether this disk carries a project-pinned toolchain that `setup` never
    /// builds or probes.
    pinned: bool,
}

impl Source {
    /// The file-name prefix of this source's disk. Pinned toolchain disks use
    /// `rust-pinned` so `status` and `prune` distinguish them from the default
    /// `rust` disk that `setup` builds and probes.
    fn disk_name(&self) -> &'static str {
        if self.pinned {
            "rust-pinned"
        } else {
            self.name
        }
    }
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

/// One entry of a walk, below a folder of its source.
#[derive(Debug, Clone)]
struct Entry {
    folder: usize,
    path: PathBuf,
    /// What it was when it was read: the copy takes nothing else for it.
    kind: FileType,
    size: u64,
}

/// What one walk found: the tool itself, or one folder added to it. Each is
/// judged alone.
#[derive(Debug)]
struct Part {
    /// The added folder as the owner is told of it; `None` for the tool.
    added: Option<PathBuf>,
    /// The folders, by their place, that it needs mounted.
    places: Vec<usize>,
    /// What goes.
    entries: Vec<Entry>,
    /// Changes with every path, size, time and link target.
    digest: Vec<u8>,
    left_out: Vec<String>,
    /// The tool holds this added folder: while it stands on the disk, the
    /// folder adds nothing to it.
    covered: bool,
    /// Why this covered folder was not read on its own, which counts only
    /// without the tool.
    unread: Option<String>,
}

impl Part {
    fn bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size).sum()
    }
}

/// What the disk of some parts holds.
#[derive(Debug)]
struct Planned {
    mounts: ToolFolders,
    digest: String,
    bytes: u64,
    folders: Vec<PathBuf>,
    /// The entries to copy of each part, nothing twice, each with the place of
    /// its folder among `folders`.
    entries: Vec<Vec<Entry>>,
}

impl Planned {
    fn of(source: &Source, parts: &[Part]) -> Self {
        // A folder of which nothing goes is not mounted: its overlay would hide
        // what the guest has there.
        let places: Vec<usize> = parts
            .iter()
            .flat_map(|part| part.places.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let folders: Vec<PathBuf> = places
            .iter()
            .map(|index| source.folders[*index].0.clone())
            .collect();
        let mut hash = Sha256::new();
        for folder in &folders {
            hash.update(folder.as_os_str().as_encoded_bytes());
            hash.update([0]);
        }
        let mut taken = HashSet::new();
        let mut bytes = 0_u64;
        let entries = parts
            .iter()
            .map(|part| {
                hash.update(&part.digest);
                let mut copied = Vec::new();
                for entry in &part.entries {
                    let place = places.iter().position(|index| *index == entry.folder);
                    let Some(folder) = place else { continue };
                    if taken.insert((folder, entry.path.clone())) {
                        bytes = bytes.saturating_add(entry.size);
                        copied.push(Entry {
                            folder,
                            ..entry.clone()
                        });
                    }
                }
                copied
            })
            .collect();
        let bins = source
            .bins
            .iter()
            .filter(|bin| folders.iter().any(|folder| bin.starts_with(folder)));
        let text = |path: &PathBuf| path.to_str().map(str::to_owned);
        Self {
            mounts: ToolFolders {
                folders: folders.iter().filter_map(text).collect(),
                bins: bins.filter_map(text).collect(),
            },
            digest: super::hexadecimal(&hash.finalize()[..8]),
            bytes,
            folders,
            entries,
        }
    }
}

/// The room a disk of `bytes` takes while it is built: the copy and the disk
/// hold the files once each.
fn needed(bytes: u64, spare: u64) -> u64 {
    bytes.saturating_mul(2).saturating_add(spare)
}

/// The sources under `home`: the known tools that are there, with the
/// toolchain the project pins, and `folders`, those of `read` as resolved.
///
/// # Errors
///
/// Returns the sentence that refuses a folder of `read`.
pub(super) fn sources(
    home: &Path,
    pinned: Option<&str>,
    folders: Vec<PathBuf>,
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
    if folders.len() > MAX_TOOL_FOLDERS {
        return Err(format!(
            "`[sandbox] read` names more than {MAX_TOOL_FOLDERS} folders"
        ));
    }
    add_folders(&mut found, folders);
    Ok(found)
}

/// Puts the folders of `[sandbox] read` where the guest sees them.
///
/// Each path belongs to the deepest folder a disk mounts over it, so that no
/// mount hides what another one brought: a folder inside a tool's mount goes
/// into that tool's disk, and a tool's mount inside an added folder gets the
/// rest of that folder's part below it.
fn add_folders(found: &mut Vec<Source>, mut folders: Vec<PathBuf>) {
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
        program_walk: false,
        pinned: false,
    };
    for folder in folders {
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

/// Why a folder of `[sandbox] read` cannot be used.
#[derive(Debug)]
enum Unusable {
    /// It may not go inside, or is no folder: no session starts, and this says
    /// why.
    Refused(String),
    /// It cannot be looked at: sessions start without it.
    Unreadable(String),
}

/// The folder `[sandbox] read` names, resolved, unless it holds or lies in one
/// of the owner's secrets. `None` for one that is not there.
fn added_folder(
    home: &Path,
    private: &[PathBuf],
    folder: &Path,
) -> Result<Option<PathBuf>, Unusable> {
    let no_folder = || {
        Unusable::Refused(format!(
            "`[sandbox] read` names {}, which is no folder",
            folder.display()
        ))
    };
    let unreadable = |error: io::Error| match error.kind() {
        io::ErrorKind::NotADirectory => no_folder(),
        _ => Unusable::Unreadable(format!("it cannot be read: {error}")),
    };
    let resolved = match fs::canonicalize(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        resolved => resolved.map_err(unreadable)?,
    };
    if !fs::metadata(&resolved).map_err(unreadable)?.is_dir() {
        return Err(no_folder());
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
        Some(secret) => Err(Unusable::Refused(format!(
            "`[sandbox] read` names {}, which is, holds or lies in {}",
            folder.display(),
            secret.display()
        ))),
        None => Ok(Some(resolved)),
    }
}

/// Where the environment moves agent homes, Pohunek's folders and the secrets
/// below the XDG folders.
fn moved_secrets() -> Vec<PathBuf> {
    let set = |variable: &str| std::env::var_os(variable).map(PathBuf::from);
    let agents = ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "PI_CODING_AGENT_DIR"]
        .into_iter()
        .filter_map(set);
    let runtime = set("XDG_RUNTIME_DIR")
        .into_iter()
        .map(|base| base.join("pohunek"));
    let below = SECRETS.iter().flat_map(|secret| {
        XDG_ROOTS.iter().filter_map(move |(variable, folder)| {
            let rest = Path::new(secret).strip_prefix(folder).ok()?;
            Some(set(variable)?.join(rest))
        })
    });
    agents
        .chain(runtime)
        .chain(below)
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
        program_walk: false,
        pinned: false,
    })
}

/// The toolchain folders under `rustup/toolchains` matching any name in
/// `wanted` (exact or followed by a target triple).
fn matching_toolchains(rustup: &Path, wanted: &[&str]) -> Vec<PathBuf> {
    children(&rustup.join("toolchains"))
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
        .collect()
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
    let default_only: Vec<&str> = default.as_deref().into_iter().collect();
    let default_toolchains = matching_toolchains(&rustup, &default_only);
    let wanted: Vec<&str> = default_only.into_iter().chain(pinned).collect();
    let mut toolchains = matching_toolchains(&rustup, &wanted);
    let has_pinned_extra = toolchains.len() > default_toolchains.len();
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
        program_walk: false,
        pinned: has_pinned_extra,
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
        program_walk: false,
        pinned: false,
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
            program_walk: false,
            pinned: false,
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

/// The places of [`EXCLUDED`] under `home` and where [`MOVED`] takes them.
fn excluded_places(home: &Path) -> Vec<PathBuf> {
    let resolved = fs::canonicalize(home).ok();
    let moved: Vec<(&str, PathBuf)> = MOVED
        .iter()
        .filter_map(|(variable, folder)| {
            let to = PathBuf::from(std::env::var_os(variable)?);
            to.is_absolute().then_some((*folder, to))
        })
        .collect();
    let mut named = Vec::new();
    for pattern in EXCLUDED {
        for home in std::iter::once(home).chain(resolved.as_deref()) {
            named.push(home.join(pattern));
        }
        for (folder, to) in &moved {
            if let Ok(rest) = Path::new(pattern).strip_prefix(folder) {
                named.push(if rest.as_os_str().is_empty() {
                    to.clone()
                } else {
                    to.join(rest)
                });
            }
        }
    }
    with_link_targets(named)
}

/// The places of the tool homes as they would lie below `folder`.
fn places_below(folder: &Path) -> Vec<PathBuf> {
    let cargo_home = CARGO_HOME_MARKS
        .iter()
        .any(|mark| fs::symlink_metadata(folder.join(mark)).is_ok());
    let named = EXCLUDED
        .iter()
        .flat_map(|pattern| {
            TOOL_HOMES.iter().filter_map(move |home| {
                let rest = Path::new(pattern).strip_prefix(home).ok()?;
                let settings = CARGO_SETTINGS.iter().any(|name| rest == Path::new(name));
                let place = folder.join(rest);
                // Cargo's own are files: a folder of such a name is another's.
                // An ordinary top-level `credentials/` directory is allowed too,
                // matching `is_place_of` for deeper directories.
                let another = (*home == ".cargo" && is_directory(&place))
                    || (*home == ".local/share/uv"
                        && rest == Path::new("credentials")
                        && is_directory(&place)
                        && !is_uv_credentials_dir(folder, &place));
                (!rest.as_os_str().is_empty() && !another && (cargo_home || !settings))
                    .then_some(place)
            })
        })
        .collect();
    with_link_targets(named)
}

/// `named` and, where a link is on the way to one of them as it is on this
/// host, where it leads: `[sandbox] read` can name the target itself.
fn with_link_targets(named: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    for place in named.iter().flat_map(|pattern| expanded(pattern)) {
        // A parent counts for a place that is not there yet.
        for part in place.ancestors() {
            let (Ok(real), Ok(rest)) = (fs::canonicalize(part), place.strip_prefix(part)) else {
                continue;
            };
            if real == part {
                continue;
            }
            let target = if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
            if !excluded(&named, &target) {
                targets.push(target);
            }
        }
    }
    let mut places = named;
    places.append(&mut targets);
    places.sort();
    places.dedup();
    places
}

/// What `pattern` names on this host, each `*` standing for what is there.
fn expanded(pattern: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for part in pattern.components() {
        if part.as_os_str() == "*" {
            found = found
                .iter()
                .flat_map(|folder| entries(folder).unwrap_or_default())
                .collect();
        } else {
            for path in &mut found {
                path.push(part);
            }
        }
    }
    found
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

/// Walks the tool of `source`, or one folder added to it, and says what it
/// holds now.
fn walk_part(
    home: &Path,
    excluded: &Excluded,
    source: &Source,
    added: Option<&Added>,
    deadline: Deadline,
) -> io::Result<Part> {
    let mut walk = Walk {
        home,
        deadline,
        excluded,
        tops: source.folders.iter().map(|(top, _)| top.clone()).collect(),
        // Only what this walk visits: the mount of another folder may not
        // answer.
        resolved: source
            .folders
            .iter()
            .enumerate()
            .map(|(index, (top, entries))| {
                if added.map_or(!entries.is_empty(), |added| added.folder == index) {
                    fs::canonicalize(top).unwrap_or_else(|_gone| top.clone())
                } else {
                    top.clone()
                }
            })
            .collect(),
        hash: Sha256::new(),
        bytes: 0,
        entries: Vec::new(),
        walked: HashSet::new(),
        left_out: Vec::new(),
        root: None,
    };
    let places = if let Some(added) = added {
        let top = &source.folders[added.folder].0;
        walk.root = Some(top.join(&added.entry));
        walk.visit(added.folder, top, &added.entry)?;
        vec![added.folder]
    } else {
        if source.program_walk {
            walk.root = source.folders.first().map(|(top, _)| top.clone());
        }
        for (index, (top, entries)) in source.folders.iter().enumerate() {
            for entry in entries {
                walk.visit(index, top, entry)?;
            }
        }
        (0..source.folders.len())
            .filter(|index| !source.folders[*index].1.is_empty())
            .collect()
    };
    Ok(Part {
        added: added.map(|added| added.named.clone()),
        places,
        entries: walk.entries,
        digest: walk.hash.finalize().to_vec(),
        left_out: walk.left_out,
        covered: false,
        unread: None,
    })
}

struct Walk<'a> {
    home: &'a Path,
    deadline: Deadline,
    excluded: &'a Excluded,
    tops: Vec<PathBuf>,
    /// Each of `tops` with its links resolved: places are kept in that form
    /// too, so an entry is asked about under both of its names.
    resolved: Vec<PathBuf>,
    hash: Sha256,
    bytes: u64,
    entries: Vec<Entry>,
    /// What `entries` holds, so that nothing is taken twice.
    walked: HashSet<(usize, PathBuf)>,
    left_out: Vec<String>,
    /// Where a folder of `[sandbox] read` lies, in the walk of one.
    root: Option<PathBuf>,
}

impl Walk<'_> {
    fn visit(&mut self, folder: usize, top: &Path, entry: &Path) -> io::Result<()> {
        // An empty entry leaves a separator at the end, so that a tool's folder
        // that is a link is walked as the folder it leads to.
        let path = top.join(entry);
        if self.walked.contains(&(folder, entry.to_path_buf())) {
            return Ok(());
        }
        let real = self.resolved[folder].join(entry);
        let among = |places: &[PathBuf]| excluded(places, &path) || excluded(places, &real);
        if among(&self.excluded.all) {
            if among(&self.excluded.below) && fs::symlink_metadata(&path).is_ok() {
                self.left_out
                    .push(format!("{} (a place of credentials)", path.display()));
            }
            return Ok(());
        }
        if self
            .root
            .as_ref()
            .is_some_and(|root| is_place_within(root, &path))
        {
            self.left_out
                .push(format!("{} (a place of credentials)", path.display()));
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
        let resolved = resolve_with_links(&path.parent().unwrap_or(path).join(target));
        let in_home = resolved.starts_with(self.home)
            || fs::canonicalize(self.home).is_ok_and(|real| resolved.starts_with(real));
        let in_tops = self
            .tops
            .iter()
            .chain(&self.resolved)
            .any(|top| resolved.starts_with(top));
        in_home && !in_tops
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
        let size = if metadata.is_file() {
            metadata.len()
        } else {
            0
        };
        self.entries.push(Entry {
            folder,
            path: entry.to_path_buf(),
            kind: metadata.file_type(),
            size,
        });
    }
}

/// The places of the tool homes, each relative to its home.
fn home_places() -> impl Iterator<Item = &'static Path> {
    EXCLUDED
        .iter()
        .flat_map(|pattern| {
            TOOL_HOMES
                .iter()
                .filter_map(move |home| Path::new(pattern).strip_prefix(home).ok())
        })
        .filter(|rest| !rest.as_os_str().is_empty())
}

/// Whether `path`, in the folder of `[sandbox] read` at `root`, is a login
/// file of an agent, a common credential file, or a place of credentials of a
/// tool home that lies at any depth of that folder. A place of more than one
/// name shows its home also above the folder, which can lie inside one.
fn is_place_within(root: &Path, path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default();
    if LOGIN_FILES.iter().any(|login| name == *login)
        || CREDENTIAL_FILES.iter().any(|cred| name == *cred)
        || CREDENTIAL_PATHS.iter().any(|rel| path.ends_with(rel))
        || name == ENV_FILE
        || name
            .as_encoded_bytes()
            .starts_with(ENV_FILE_PREFIX.as_bytes())
        || name
            .as_encoded_bytes()
            .starts_with(COPIED_LOGIN_FILE.as_bytes())
    {
        return true;
    }
    path.ancestors().skip(1).any(|home| {
        let Ok(below) = path.strip_prefix(home) else {
            return false;
        };
        let inside = home.starts_with(root);
        home_places()
            .filter(|rest| inside || rest.components().count() > 1)
            .any(|rest| is_place_of(home, below, rest))
    })
}

/// Whether `below`, relative to the folder `home`, is the place `rest` of a
/// tool home there. A place of one plain name needs a sign that `home` is that
/// tool's, as any folder can hold a file of such a name. Cargo keeps its
/// settings and tokens in files, so a folder of one of these names is not its.
fn is_place_of(home: &Path, below: &Path, rest: &Path) -> bool {
    let mut parts = below.components();
    let same = rest.components().all(|wanted| {
        parts
            .next()
            .is_some_and(|part| wanted.as_os_str() == "*" || wanted == part)
    });
    if rest.as_os_str().is_empty() || !same || parts.next().is_some() {
        return false;
    }
    if rest.components().count() > 1 || rest == Path::new("credentials.toml") {
        return true;
    }
    let cargo = CARGO_HOME_MARKS
        .iter()
        .any(|mark| fs::symlink_metadata(home.join(mark)).is_ok());
    let folder = is_directory(&home.join(below));
    if CARGO_SETTINGS.iter().any(|name| rest == Path::new(name)) {
        return cargo && !folder;
    }
    // uv keeps a folder of this name, with a file of tokens in it.
    if folder {
        return is_uv_credentials_dir(home, &home.join(below));
    }
    cargo
        || home.file_name().is_some_and(|name| name == "uv")
        || fs::symlink_metadata(home.join("credentials.toml")).is_ok()
}

/// Whether `place` (a directory directly inside `home`) looks like uv's
/// credentials store rather than an ordinary directory named `credentials`.
fn is_uv_credentials_dir(home: &Path, place: &Path) -> bool {
    home.file_name().is_some_and(|name| name == "uv")
        || fs::symlink_metadata(place.join("credentials.toml")).is_ok()
}

/// Where the links below `root` that are places of credentials lead, and the
/// places that lie behind a link to a folder: neither must arrive under another
/// name.
fn linked_places(root: &Path, deadline: Deadline) -> io::Result<Vec<PathBuf>> {
    let mut targets = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        deadline.check()?;
        // What cannot be listed, the walk says.
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_symlink() {
                let Ok(target) = fs::canonicalize(&path) else {
                    continue;
                };
                if is_place_within(root, &path) {
                    targets.push(target);
                } else if target.is_dir() {
                    targets.extend(places_through(&path, &target));
                }
            }
        }
    }
    Ok(targets)
}

/// The places of the tool homes that lie behind the links on the way to
/// `named`, followed one by one: a folder is known by each path that leads to
/// it, not by the resolved one alone.
fn places_on_the_way(named: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut current = named.to_path_buf();
    for _followed in 0..MAX_LINKS_ON_THE_WAY {
        let Some((link, rest)) = first_link(&current) else {
            break;
        };
        let (Ok(target), Ok(to)) = (fs::canonicalize(&link), fs::read_link(&link)) else {
            break;
        };
        // The link may be the folder itself, or lie above or below a place.
        found.extend(places_through(&link, &target));
        current = link.parent().unwrap_or(&link).join(to).join(rest);
    }
    found
}

/// Resolves `path` by following each symlink before collapsing any later `..`
/// (up to [`MAX_LINKS_ON_THE_WAY`] hops). Unlike `fs::canonicalize`, it still
/// returns a best-effort path when the final component does not exist.
fn resolve_with_links(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _followed in 0..MAX_LINKS_ON_THE_WAY {
        let Some((link, rest)) = first_link(&current) else {
            return normalize_lexical(&current);
        };
        let Ok(to) = fs::read_link(&link) else {
            return normalize_lexical(&current);
        };
        current = link.parent().unwrap_or(&link).join(to).join(rest);
    }
    normalize_lexical(&current)
}

/// Collapses `.` and `..` lexically without touching the filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            part => resolved.push(part),
        }
    }
    resolved
}

/// The first link on `path`, and what of the path follows it. A `..` is taken
/// away only up to that link: behind a link it leads to the folder above the
/// place where the link ends.
fn first_link(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut walked = PathBuf::new();
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        match part {
            Component::ParentDir => {
                walked.pop();
            }
            Component::CurDir => {}
            part => walked.push(part),
        }
        if fs::symlink_metadata(&walked).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Some((walked, parts.as_path().to_path_buf()));
        }
    }
    None
}

/// The places of the tool homes and common credential paths that lie behind
/// the link at `link` to the folder `target`, where they are on this host: a
/// version that a tool manager links in is still that version, and a symlinked
/// `.docker` directory still hides its `config.json`.
fn places_through(link: &Path, target: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for home in link.ancestors().skip(1) {
        let Ok(below) = link.strip_prefix(home) else {
            continue;
        };
        let depth = below.components().count();
        for place in home_places().chain(CREDENTIAL_PATHS.iter().map(Path::new)) {
            let wanted: Vec<_> = place.components().collect();
            let on_the_way = depth < wanted.len()
                && wanted
                    .iter()
                    .zip(below.components())
                    .all(|(wanted, part)| wanted.as_os_str() == "*" || *wanted == part);
            if !on_the_way {
                continue;
            }
            let rest: PathBuf = wanted[depth..].iter().collect();
            found.extend(
                expanded(&target.join(rest))
                    .iter()
                    .filter_map(|place| fs::canonicalize(place).ok()),
            );
        }
    }
    found
}

/// The tree a disk is written from. It goes with its owner, so that no way out
/// of a build leaves it, also the one of a copy that is finished after its
/// caller gave up.
#[derive(Debug)]
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(error) = remove_tree(&self.0) {
            tracing::warn!(tree = %self.0.display(), %error, "the copy of a tool folder is kept");
        }
    }
}

/// Copies `entries` of `folders` into `staged`, folder `i` into its directory
/// `i`, keeping modes and links.
///
/// Nothing is written through a link: the owner may change the folders after
/// they were read, and a link of the copy can lead back to the owner's files.
///
/// # Errors
///
/// Returns the error of a file that cannot be copied or is no longer what was
/// read, with its path.
fn stage(
    folders: &[PathBuf],
    entries: &[Entry],
    staged: &Path,
    deadline: Deadline,
) -> io::Result<()> {
    for index in 0..folders.len() {
        fs::create_dir_all(staged.join(index.to_string()))?;
    }
    for entry in entries {
        if entry.path.as_os_str().is_empty() {
            continue;
        }
        let from = folders[entry.folder].join(&entry.path);
        let top = staged.join(entry.folder.to_string());
        let to = top.join(&entry.path);
        let copied = (|| {
            let parents: Vec<&Path> = entry.path.ancestors().skip(1).collect();
            for parent in parents.into_iter().rev() {
                directory_of_the_copy(&top.join(parent))?;
            }
            let metadata = fs::symlink_metadata(&from)?;
            if metadata.file_type() != entry.kind {
                return Err(io::Error::other("it changed while the folders were read"));
            }
            if metadata.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&from)?, &to)
            } else if metadata.is_dir() {
                directory_of_the_copy(&to)
            } else {
                copy(&from, &to, &metadata, deadline)
            }
        })();
        copied.map_err(|error: io::Error| {
            io::Error::new(error.kind(), format!("{}: {error}", from.display()))
        })?;
    }
    Ok(())
}

/// Makes the directory `path` of the copy, unless one is there; a link is none.
fn directory_of_the_copy(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && is_directory(path) => Ok(()),
        made => made,
    }
}

/// [`fs::copy`] that stops at `deadline`, follows no link at `from` and writes
/// a file of its own at `to`.
fn copy(from: &Path, to: &Path, metadata: &Metadata, deadline: Deadline) -> io::Result<()> {
    let no_follow = rustix::fs::OFlags::NOFOLLOW.bits().cast_signed();
    let mut input = fs::File::options()
        .read(true)
        .custom_flags(no_follow)
        .open(from)?;
    let mut output = fs::File::options().write(true).create_new(true).open(to)?;
    loop {
        deadline.check()?;
        // A test holds the copy of one file, so that a stalled copy can be
        // seen. A release build has no hold and copies without one.
        #[cfg(feature = "test-util")]
        super::hold::wait(from);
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
    /// The longest one part of the tool work may take under `budget`.
    fn part_limit(&self, budget: Option<Budget>) -> Duration {
        budget.map_or(self.config.part_deadline, |budget| budget.tools_part())
    }

    /// Builds the disks of the known tools ahead of the first session, which
    /// then waits only for what changed. What is left out is said at a create.
    pub(super) async fn build_known_tools(&self, images: &Images) -> Vec<ToolDisk> {
        let mut notes = Vec::new();
        let mut disks = Vec::new();
        match self.tool_disks(images, None, &mut notes, None).await {
            Ok(built) => disks = built,
            Err(error) => {
                tracing::warn!(error = %error.msg, "the tool disks are not built");
            }
        }
        for note in notes {
            tracing::info!(note = %note.escape_debug(), "a tool folder is not in the sandbox");
        }
        disks
    }

    /// What `doctor` says about the folders of `[sandbox] read`: the refusal
    /// of one that keeps sessions from starting, else the ones a session would
    /// start without. `None` when all of them go. It answers within `wait`.
    pub(super) async fn read_folder_problem(&self, wait: Duration) -> Option<String> {
        let mut without = Vec::new();
        for (named, found) in self.look_at_read(wait).await {
            match found {
                Found::Folder(..) | Found::Absent => {}
                Found::Refused(refusal) => {
                    return Some(format!("sandboxed sessions do not start: {refusal}"));
                }
                Found::Failed(reason) => without.push(left_out(&named, &reason)),
                Found::Unanswered => {
                    let reason = format!("it was not read within {} s", wait.as_secs());
                    without.push(left_out(&named, &reason));
                }
            }
        }
        (!without.is_empty()).then(|| {
            format!(
                "sandboxed sessions start without a folder: {}",
                without.join("; ")
            )
        })
    }

    /// The folders of `[sandbox] read` as they are now. Each is looked at in a
    /// task of its own, all under one deadline of `wait`, so that one on a mount
    /// that does not answer costs no other its place; its thread is left behind.
    async fn look_at_read(&self, wait: Duration) -> Vec<(PathBuf, Found)> {
        let deadline = tokio::time::Instant::now() + wait;
        let tasks: Vec<_> = self
            .config
            .read
            .iter()
            .map(|named| {
                let home = self.config.home.clone();
                let private = self.config.directory.clone();
                let folder = named.clone();
                let task = tokio::task::spawn_blocking(move || {
                    let private = std::slice::from_ref(&private);
                    match added_folder(&home, private, &folder) {
                        Ok(Some(resolved)) => {
                            let mut below = places_below(&resolved);
                            below.extend(places_on_the_way(&folder));
                            Found::Folder(resolved, below)
                        }
                        Ok(None) => Found::Absent,
                        Err(Unusable::Refused(refusal)) => Found::Refused(refusal),
                        Err(Unusable::Unreadable(reason)) => Found::Failed(reason),
                    }
                });
                (named.clone(), task)
            })
            .collect();
        let mut found = Vec::new();
        for (named, task) in tasks {
            let looked = match tokio::time::timeout_at(deadline, task).await {
                Ok(Ok(looked)) => looked,
                Ok(Err(error)) => Found::Failed(error.to_string()),
                Err(_elapsed) => Found::Unanswered,
            };
            found.push((named, looked));
        }
        found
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
        budget: Option<Budget>,
    ) -> Result<Vec<ToolDisk>, ProtocolError> {
        let home = self.config.home.clone();
        if out_of_tools(budget) {
            notes.push(
                "no tool is inside: the create budget ran out before the tool folders were read"
                    .to_owned(),
            );
            return Ok(Vec::new());
        }
        let (folders, below) = self.added_folders(notes, budget).await?;
        let directory = self.config.directory.join(TOOLS);
        let leftovers = directory.clone();
        let found = tokio::task::spawn_blocking(move || {
            remove_leftovers(&leftovers);
            let sources = sources(&home, pinned.as_deref(), folders)?;
            let mut excluded = excluded_places(&home);
            excluded.extend(below.iter().cloned());
            Ok::<_, String>((sources, excluded, below))
        });
        // This bounds a call into a mount that does not answer, whose thread is
        // left behind.
        let allowed = self.part_limit(budget);
        let backstop = backstop_limit(budget, allowed);
        let Ok(found) = tokio::time::timeout(backstop, found).await else {
            notes.push(format!(
                "no tool is inside: the folders were not read within {} s",
                allowed.as_secs()
            ));
            return Ok(Vec::new());
        };
        let (sources, excluded, below) = match found {
            Ok(Ok(found)) => found,
            Ok(Err(refusal)) => return Err(refused_read(&refusal)),
            Err(error) => {
                return Err(unavailable(&error.to_string(), "run `pohunek doctor`"));
            }
        };
        if let Err(error) = create_private_directory(&directory) {
            notes.push(format!("no tool is inside: {error}"));
            return Ok(Vec::new());
        }
        let sources: Vec<Arc<Source>> = sources.into_iter().map(Arc::new).collect();
        // What a link of one folder keeps out, no other folder brings in.
        let (linked, unread) = self.linked(&sources, budget).await;
        let excluded = Excluded {
            all: excluded.into_iter().chain(linked.clone()).collect(),
            below: below.into_iter().chain(linked).collect(),
        };
        let mut disks = Vec::new();
        for (source, unread) in sources.into_iter().zip(unread) {
            if out_of_tools(budget) {
                notes.push(format!(
                    "{} is left out: the create budget ran out before it was read",
                    source.name
                ));
                continue;
            }
            let parts = self.parts(&source, &excluded, &unread, notes, budget).await;
            if let Some(disk) = self
                .tool_disk(images, &directory, &source, parts, notes, budget)
                .await
            {
                disks.push(disk);
            }
        }
        keep_notes(&directory, notes);
        Ok(disks)
    }

    /// Resolves and walks the agent program layout using the exact same link
    /// scan and credential/secret exclusion rules as [`Self::program_disk`].
    async fn prepare_program_parts(
        &self,
        runtime_id: &str,
        programs: &[SandboxProgram],
        program_notes: &mut Vec<String>,
        budget: Option<Budget>,
    ) -> Result<(Arc<Source>, PathBuf, Vec<Part>), ProtocolError> {
        let home = self.config.home.clone();
        let private = self.config.directory.clone();
        let candidates = programs.to_vec();
        let runtime = runtime_id.to_owned();
        let allowed = self.part_limit(budget);
        let backstop = backstop_limit(budget, allowed);
        let resolved = tokio::time::timeout(
            backstop,
            tokio::task::spawn_blocking(move || {
                resolve_program_layout(&home, &[private], &runtime, &candidates)
            }),
        )
        .await
        .map_err(|_elapsed| {
            agent_unsupported(format!(
                "finding the installed program for `{runtime_id}` timed out"
            ))
        })?
        .map_err(|error| {
            agent_unsupported(format!(
                "finding the installed program for `{runtime_id}` failed: {error}"
            ))
        })?;
        let (source, exec) = match resolved {
            Ok(found) => found,
            Err(reason) => return Err(agent_unsupported(format!("{runtime_id}: {reason}"))),
        };
        let linked_root = source.folders[0].0.clone();
        let linked_allowed = self.part_limit(budget);
        let linked_backstop = backstop_limit(budget, linked_allowed);
        let linked_targets = tokio::time::timeout(
            linked_backstop,
            tokio::task::spawn_blocking(move || {
                let mut found = places_on_the_way(&linked_root);
                found.extend(linked_places(
                    &linked_root,
                    Deadline::after(linked_allowed),
                )?);
                Ok::<_, io::Error>(found)
            }),
        )
        .await
        .map_err(|_elapsed| {
            agent_unsupported(format!(
                "scanning links in the program directory for `{runtime_id}` timed out"
            ))
        })?
        .map_err(|error| {
            agent_unsupported(format!(
                "scanning links in the program directory for `{runtime_id}` failed: {error}"
            ))
        })?
        .map_err(|error| {
            agent_unsupported(format!(
                "scanning links in the program directory for `{runtime_id}` failed: {error}"
            ))
        })?;
        let excluded = {
            let home = self.config.home.clone();
            let mut all = excluded_places(&home);
            all.extend(linked_targets);
            Excluded {
                all: Arc::from(all),
                below: Arc::from(Vec::new()),
            }
        };
        let source = Arc::new(source);
        let parts = self
            .parts(&source, &excluded, &[], program_notes, budget)
            .await;
        Ok((source, exec, parts))
    }

    /// Walks the program disk for `runtime_id` without invoking the supervisor
    /// image builder, returning `(exec_guest, included_paths, left_out)`. Only
    /// available with `test-util` so contract tests can assert credential and
    /// `.env` exclusions without KVM.
    ///
    /// # Errors
    ///
    /// Returns the same `sandbox_agent_unsupported` errors as
    /// [`Self::program_disk`].
    #[cfg(feature = "test-util")]
    pub async fn inspect_program_disk_entries(
        &self,
        runtime_id: &str,
        programs: &[SandboxProgram],
    ) -> Result<(PathBuf, Vec<PathBuf>, Vec<String>), ProtocolError> {
        let mut walk_notes = Vec::new();
        let (source, exec, parts) = self
            .prepare_program_parts(runtime_id, programs, &mut walk_notes, None)
            .await?;
        let mut included = Vec::new();
        let mut left_out = Vec::new();
        for part in parts {
            let top = &source.folders[0].0;
            for entry in part.entries {
                included.push(top.join(entry.path));
            }
            left_out.extend(part.left_out);
        }
        Ok((exec, included, left_out))
    }

    /// Finds the first existing, policy-compliant program layout of `programs`
    /// and builds (or reuses) its cached tool disk.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_agent_unsupported` listing every candidate path looked
    /// at when no layout matches or when a layout resolves outside the allowed
    /// roots or into a credential directory.
    pub(super) async fn program_disk(
        &self,
        images: &Images,
        runtime_id: &str,
        programs: &[SandboxProgram],
        notes: &mut Vec<String>,
        budget: Option<Budget>,
    ) -> Result<ProgramDisk, ProtocolError> {
        let mut program_notes = Vec::new();
        let (source, exec, parts) = self
            .prepare_program_parts(runtime_id, programs, &mut program_notes, budget)
            .await?;
        let directory = self.config.directory.join(TOOLS);
        create_private_directory(&directory)
            .map_err(|error| unavailable(&error.to_string(), "run `pohunek doctor`"))?;
        let Some(disk) = self
            .tool_disk(
                images,
                &directory,
                &source,
                parts,
                &mut program_notes,
                budget,
            )
            .await
        else {
            let detail = if program_notes.is_empty() {
                "its program disk could not be built".to_owned()
            } else {
                program_notes.join("; ")
            };
            return Err(agent_unsupported(format!(
                "no usable program disk for `{runtime_id}`: {detail}"
            )));
        };
        notes.extend(program_notes);
        Ok(ProgramDisk { disk, exec })
    }

    /// The folders of `[sandbox] read`, resolved, and the places left out below
    /// them; `notes` takes the ones that are not there or not read in time.
    async fn added_folders(
        &self,
        notes: &mut Vec<String>,
        budget: Option<Budget>,
    ) -> Result<(Vec<PathBuf>, Vec<PathBuf>), ProtocolError> {
        self.added_folders_with(notes, budget, |wait| self.look_at_read(wait))
            .await
    }

    /// [`Self::added_folders`] parameterized by the lookup function so tests
    /// can verify the deadline passed to `look_at_read` on virtual time.
    async fn added_folders_with<F, Fut>(
        &self,
        notes: &mut Vec<String>,
        budget: Option<Budget>,
        look: F,
    ) -> Result<(Vec<PathBuf>, Vec<PathBuf>), ProtocolError>
    where
        F: FnOnce(Duration) -> Fut,
        Fut: std::future::Future<Output = Vec<(PathBuf, Found)>>,
    {
        let allowed = self.part_limit(budget);
        let mut folders = Vec::new();
        let mut below = Vec::new();
        if out_of_tools(budget) {
            for named in &self.config.read {
                notes.push(left_out(
                    named,
                    "the create budget ran out before it was read",
                ));
            }
            return Ok((folders, below));
        }
        // `look_at_read` has no inner cooperative deadline, so pass `allowed`
        // directly instead of `backstop_limit` (which would double `part_deadline`).
        for (named, found) in look(allowed).await {
            match found {
                Found::Folder(folder, places) => {
                    folders.push(folder);
                    below.extend(places);
                }
                // Not there on this host is no reason to start no session.
                Found::Absent => notes.push(format!(
                    "`[sandbox] read` names {}, which is not there",
                    named.display()
                )),
                Found::Refused(refusal) => return Err(refused_read(&refusal)),
                Found::Failed(reason) => notes.push(left_out(&named, &reason)),
                Found::Unanswered => {
                    let reason = format!("it was not read within {} s", allowed.as_secs());
                    notes.push(left_out(&named, &reason));
                }
            }
        }
        Ok((folders, below))
    }

    /// Where the links of the added folders of all `sources` lead that nothing
    /// may arrive from, and for each added folder why its links were not read,
    /// which leaves it out. Read before any folder is walked.
    async fn linked(
        &self,
        sources: &[Arc<Source>],
        budget: Option<Budget>,
    ) -> (Vec<PathBuf>, Vec<Vec<Option<String>>>) {
        let mut linked = Vec::new();
        let mut unread = Vec::new();
        for source in sources {
            let mut reasons = Vec::new();
            for added in &source.added {
                if out_of_tools(budget) {
                    reasons.push(Some(
                        "the create budget ran out before its links were read".to_owned(),
                    ));
                    continue;
                }
                let allowed = self.part_limit(budget);
                let root = source.folders[added.folder].0.join(&added.entry);
                let read = tokio::task::spawn_blocking(move || {
                    linked_places(&root, Deadline::after(allowed))
                });
                let backstop = backstop_limit(budget, allowed);
                let read = match tokio::time::timeout(backstop, read).await {
                    Ok(Ok(read)) => read,
                    Ok(Err(error)) => Err(io::Error::other(error)),
                    Err(_elapsed) => Err(io::Error::other(format!(
                        "it was not read within {} s",
                        allowed.as_secs()
                    ))),
                };
                reasons.push(match read {
                    Ok(places) => {
                        linked.extend(places);
                        None
                    }
                    Err(error) => Some(error.to_string()),
                });
            }
            unread.push(reasons);
        }
        (linked, unread)
    }

    /// The tool of `source` and each folder added to it, as far as each can be
    /// read within its own deadline; `unread` names the added folders that are
    /// not to be walked, with why.
    async fn parts(
        &self,
        source: &Arc<Source>,
        excluded: &Excluded,
        unread: &[Option<String>],
        notes: &mut Vec<String>,
        budget: Option<Budget>,
    ) -> Vec<Part> {
        let tool = source
            .folders
            .iter()
            .any(|(_, entries)| !entries.is_empty())
            .then_some(None);
        let wanted = tool.into_iter().chain((0..source.added.len()).map(Some));
        let mut parts: Vec<Part> = Vec::new();
        for added in wanted {
            let refused = added.and_then(|at| unread[at].clone());
            let (home, source_of, excluded) = (
                self.config.home.clone(),
                Arc::clone(source),
                excluded.clone(),
            );
            let allowed = self.part_limit(budget);
            let walked = if let Some(reason) = refused {
                Err(io::Error::other(reason))
            } else if out_of_tools(budget) {
                Err(io::Error::other(
                    "the create budget ran out before it was read",
                ))
            } else {
                let walk = tokio::task::spawn_blocking(move || {
                    let added = added.map(|at| &source_of.added[at]);
                    walk_part(
                        &home,
                        &excluded,
                        &source_of,
                        added,
                        Deadline::after(allowed),
                    )
                });
                let backstop = backstop_limit(budget, allowed);
                match tokio::time::timeout(backstop, walk).await {
                    Ok(Ok(walked)) => walked,
                    Ok(Err(error)) => Err(io::Error::other(error)),
                    Err(_elapsed) => Err(io::Error::other(format!(
                        "it was not read within {} s",
                        allowed.as_secs()
                    ))),
                }
            };
            let added = added.map(|at| &source.added[at]);
            let covered = added.is_some_and(|added| {
                parts.iter().any(|part| {
                    part.added.is_none()
                        && part
                            .entries
                            .iter()
                            .any(|entry| entry.folder == added.folder && entry.path == added.entry)
                })
            });
            match (walked, added) {
                (Ok(part), _) => parts.push(Part { covered, ..part }),
                (Err(error), Some(added)) if covered => parts.push(Part {
                    added: Some(added.named.clone()),
                    places: Vec::new(),
                    entries: Vec::new(),
                    digest: Vec::new(),
                    left_out: Vec::new(),
                    covered,
                    unread: Some(error.to_string()),
                }),
                (Err(error), Some(added)) => notes.push(left_out(&added.named, &error.to_string())),
                (Err(error), None) => notes.push(format!("{} is left out: {error}", source.name)),
            }
        }
        parts
    }

    /// The disk of as many of `parts` as go: what does not is dropped and
    /// named, added folders first. `None` when nothing is left.
    async fn tool_disk(
        &self,
        images: &Images,
        directory: &Path,
        source: &Source,
        mut parts: Vec<Part>,
        notes: &mut Vec<String>,
        budget: Option<Budget>,
    ) -> Option<ToolDisk> {
        loop {
            let tool = parts.iter().any(|part| part.added.is_none());
            if !tool {
                parts.retain(|part| match (&part.added, &part.unread) {
                    (Some(named), Some(reason)) => {
                        notes.push(left_out(named, reason));
                        false
                    }
                    _ => true,
                });
            }
            if parts.is_empty() {
                return None;
            }
            let planned = Planned::of(source, &parts);
            let disk = directory.join(format!("{}-{}.ext4", source.disk_name(), planned.digest));
            let mounts = planned.mounts.clone();
            let failure = if disk.is_file() {
                None
            } else {
                self.build_disk(images, directory, source, &parts, planned, &disk, budget)
                    .await
                    .err()
            };
            let Some((failed, reason)) = failure else {
                say_left_out(source.name, &parts, notes);
                // Said only now: the tool may have been dropped on the way.
                let covered = parts.iter().filter(|part| tool && part.covered);
                for named in covered.filter_map(|part| part.added.as_ref()) {
                    notes.push(format!(
                        "`[sandbox] read` names {}, which a tool folder covers already",
                        named.display()
                    ));
                }
                return Some(ToolDisk { path: disk, mounts });
            };
            // The one that failed, else the largest added folder that takes
            // room of its own, else the tool.
            let dropped = failed
                .or_else(|| {
                    (0..parts.len())
                        .filter(|at| parts[*at].added.is_some() && !(tool && parts[*at].covered))
                        .max_by_key(|at| parts[*at].bytes())
                })
                .or_else(|| parts.iter().position(|part| part.added.is_none()))?;
            match parts.remove(dropped).added {
                Some(named) => notes.push(left_out(&named, &reason)),
                None => notes.push(format!("{} is left out: {reason}", source.name)),
            }
        }
    }

    /// Writes the disk of `planned`. An error names the part that caused it,
    /// when one did.
    #[expect(
        clippy::too_many_arguments,
        reason = "the disk takes its host inputs plus the create budget"
    )]
    async fn build_disk(
        &self,
        images: &Images,
        directory: &Path,
        source: &Source,
        parts: &[Part],
        planned: Planned,
        disk: &Path,
        budget: Option<Budget>,
    ) -> Result<(), (Option<usize>, String)> {
        let free = free_bytes(directory).map_err(|error| (None, error.to_string()))?;
        let spare = self.config.tool_spare_bytes;
        let room = needed(planned.bytes, spare);
        if free < room {
            // A tool that does not fit on its own makes way for no folder.
            let tool = parts.iter().position(|part| part.added.is_none());
            let too_large = tool.filter(|at| needed(parts[*at].bytes(), spare) > free);
            let reason = format!(
                "its disk needs {} MiB and {} MiB are free",
                room / MIB,
                free / MIB
            );
            return Err((too_large, reason));
        }
        let number = self.staged.fetch_add(1, Ordering::Relaxed);
        let stem = format!("{}-{}", source.disk_name(), planned.digest);
        let mut staged =
            Staged(directory.join(format!("{stem}{TREE}{}-{number}", std::process::id())));
        let folders = Arc::new(planned.folders);
        for (at, entries) in planned.entries.into_iter().enumerate() {
            if out_of_tools(budget) {
                return Err((
                    None,
                    "the create budget ran out before it was copied".to_owned(),
                ));
            }
            let allowed = self.part_limit(budget);
            let folders = Arc::clone(&folders);
            let copy = tokio::task::spawn_blocking(move || {
                let copied = stage(&folders, &entries, &staged.0, Deadline::after(allowed));
                (staged, copied)
            });
            let backstop = backstop_limit(budget, allowed);
            let copied = match tokio::time::timeout(backstop, copy).await {
                Ok(Ok(copied)) => copied,
                Ok(Err(error)) => return Err((Some(at), error.to_string())),
                Err(_elapsed) => {
                    let reason = format!("it was not copied within {} s", allowed.as_secs());
                    return Err((Some(at), reason));
                }
            };
            staged = copied.0;
            if let Err(error) = copied.1 {
                remove_staged(staged).await;
                return Err((Some(at), format!("it cannot be copied: {error}")));
            }
        }
        let request = Action::Seed {
            repository: staged.0.clone(),
            disk: disk.to_path_buf(),
        };
        // The tool share, not the whole budget: a stalled write may not eat the
        // room the instance is kept.
        let built = self
            .ask_within(images, request, self.part_limit(budget))
            .await;
        // The copy is of no use once the disk is written, or could not be.
        remove_staged(staged).await;
        match built {
            Ok(Reply::Done) => Ok(()),
            Ok(reply) => {
                remove_disk(directory, disk);
                Err((None, format!("its disk cannot be written: {reply:?}")))
            }
            Err(error) => {
                remove_disk(directory, disk);
                Err((None, error.msg))
            }
        }
    }

    /// The toolchain the project pins at the commit `work` starts from.
    pub(super) async fn pinned_toolchain(
        &self,
        work: &Work,
        budget: Option<Budget>,
    ) -> Option<String> {
        for name in PIN_FILES {
            if out_of_tools(budget) {
                return None;
            }
            let file = format!("{}:{name}", work.checkout.commit);
            let allowed = self.part_limit(budget);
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

async fn remove_staged(staged: Staged) {
    if let Err(error) = tokio::task::spawn_blocking(move || drop(staged)).await {
        tracing::warn!(%error, "the copy of a tool folder may be kept");
    }
}

/// Removes the trees a daemon that ended during a build left behind. The ones
/// of this process are in use or go with their build.
fn remove_leftovers(directory: &Path) {
    let own = format!("{TREE}{}-", std::process::id());
    for path in entries(directory).unwrap_or_default() {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.contains(TREE) && !name.contains(&own) {
            drop(Staged(path));
        }
    }
}

fn refused_read(refusal: &str) -> ProtocolError {
    unavailable(refusal, "change `[sandbox] read` in the host configuration")
}

pub(super) fn agent_unsupported(message: String) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_AGENT_UNSUPPORTED_CODE,
        message,
        Some(
            "install the agent in a supported location or start a shell session in the sandbox"
                .to_owned(),
        ),
    )
}

/// Resolves the first existing, policy-compliant program layout from
/// `programs` under `home`.
pub(super) fn resolve_program_layout(
    home: &Path,
    private: &[PathBuf],
    runtime_id: &str,
    programs: &[SandboxProgram],
) -> Result<(Source, PathBuf), String> {
    if programs.is_empty() {
        return Err("the runtime recipe declares no [[sandbox.program]] layout".to_owned());
    }
    let canonical_home = fs::canonicalize(home).unwrap_or_else(|_missing| home.to_path_buf());
    let mut looked = Vec::new();
    for candidate in programs {
        let declared_root = candidate.root();
        if !is_allowed_program_root(declared_root) {
            return Err(format!(
                "program root `{declared_root}` is outside the allowed locations"
            ));
        }
        let expanded_root = if let Some(rest) = declared_root.strip_prefix("~/") {
            home.join(rest)
        } else {
            PathBuf::from(declared_root)
        };
        looked.push(format!(
            "{}",
            expanded_root.join(candidate.exec()).display()
        ));
        let resolved_root = match fs::canonicalize(&expanded_root) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "program root `{}` could not be resolved: {error}",
                    expanded_root.display()
                ));
            }
        };
        if !fs::metadata(&resolved_root).is_ok_and(|meta| meta.is_dir()) {
            return Err(format!(
                "program root `{}` is not a directory",
                expanded_root.display()
            ));
        }
        check_resolved_program_root(&canonical_home, private, declared_root, &resolved_root)?;
        let Some((entries, exec_guest)) = resolve_program_exec(
            home,
            &resolved_root,
            runtime_id,
            candidate.exec(),
            candidate.siblings(),
            &mut looked,
        )?
        else {
            continue;
        };
        let mut bins = Vec::new();
        if let Some(parent) = exec_guest.parent() {
            if parent != Path::new("/") && parent.starts_with(&resolved_root) {
                bins.push(parent.to_path_buf());
            }
        }
        return Ok((
            Source {
                name: "agent",
                folders: vec![(resolved_root, entries)],
                added: Vec::new(),
                bins,
                program_walk: true,
                pinned: false,
            },
            exec_guest,
        ));
    }
    Err(format!(
        "no supported program install was found; looked at: {}",
        looked.join(", ")
    ))
}

/// Ensures the canonicalized program root still lies inside an allowed root
/// and never touches a secret directory (other than the exact parent of a
/// compiled `PROGRAM_ROOTS` entry, e.g. `.codex` for
/// `.codex/packages/standalone`).
fn check_resolved_program_root(
    canonical_home: &Path,
    private: &[PathBuf],
    declared_root: &str,
    resolved_root: &Path,
) -> Result<(), String> {
    let program_root_match = declared_root.strip_prefix("~/").and_then(|rest| {
        let rest_path = Path::new(rest);
        PROGRAM_ROOTS
            .iter()
            .copied()
            .find(|allowed| rest_path.starts_with(allowed))
    });
    let in_allowed_system = ["/usr/lib", "/usr/local/lib", "/opt"].iter().any(|parent| {
        let parent = Path::new(parent);
        let canonical_parent =
            fs::canonicalize(parent).unwrap_or_else(|_missing| parent.to_path_buf());
        (resolved_root.starts_with(parent) && resolved_root != parent)
            || (resolved_root.starts_with(&canonical_parent) && resolved_root != canonical_parent)
    });
    let in_allowed_home = declared_root.strip_prefix("~/").is_some_and(|rest| {
        let rest_path = Path::new(rest);
        let expected = canonical_home.join(rest_path);
        PROGRAM_ROOTS
            .iter()
            .chain(HOME_TOOL_ROOTS.iter())
            .any(|allowed| {
                let allowed_dir = canonical_home.join(allowed);
                rest_path.starts_with(allowed)
                    && resolved_root.starts_with(&allowed_dir)
                    && resolved_root.starts_with(&expected)
            })
    });
    if !in_allowed_system && !in_allowed_home {
        return Err(format!(
            "program root `{declared_root}` resolves to `{}`, outside the allowed locations",
            resolved_root.display()
        ));
    }
    let secrets = SECRETS
        .iter()
        .map(|name| canonical_home.join(name))
        .chain(private.iter().cloned())
        .chain(moved_secrets());
    for secret in secrets {
        let secret = fs::canonicalize(&secret).unwrap_or_else(|_missing| secret.clone());
        let exempted = program_root_match.is_some_and(|allowed| {
            let allowed_dir = canonical_home.join(allowed);
            resolved_root.starts_with(&allowed_dir)
                && allowed_dir.starts_with(&secret)
                && allowed_dir != secret
        });
        if exempted {
            continue;
        }
        if resolved_root.starts_with(&secret) || secret.starts_with(resolved_root) {
            return Err(format!(
                "program root `{declared_root}` resolves to `{}`, which is, holds or lies in `{}`",
                resolved_root.display(),
                secret.display()
            ));
        }
    }
    Ok(())
}

/// Resolves the executable inside `resolved_root` and decides which entries to
/// copy onto the program disk.
///
/// When `exec` names a directory inside `resolved_root` (a versioned install
/// layout such as `versions/`), only the single target of
/// `~/.local/bin/<runtime_id>` that resolves into that directory is copied.
fn resolve_program_exec(
    home: &Path,
    resolved_root: &Path,
    runtime_id: &str,
    exec: &str,
    siblings: &[String],
    looked: &mut [String],
) -> Result<Option<(Vec<PathBuf>, PathBuf)>, String> {
    let candidate = resolved_root.join(exec);
    let resolved_exec = match fs::canonicalize(&candidate) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "program executable `{}` could not be resolved: {error}",
                candidate.display()
            ));
        }
    };
    if !resolved_exec.starts_with(resolved_root) {
        return Err(format!(
            "program executable `{}` resolves outside `{}`",
            candidate.display(),
            resolved_root.display()
        ));
    }
    let Ok(meta) = fs::metadata(&resolved_exec) else {
        return Ok(None);
    };
    if meta.is_dir() {
        let mut components = Path::new(runtime_id).components();
        let is_single_name = matches!(components.next(), Some(std::path::Component::Normal(_)))
            && components.next().is_none();
        if !is_single_name {
            return Ok(None);
        }
        let link = home.join(".local/bin").join(runtime_id);
        let Ok(target) = fs::canonicalize(&link) else {
            return Ok(None);
        };
        if !target.starts_with(&resolved_exec)
            || !fs::metadata(&target).is_ok_and(|target_meta| target_meta.is_file())
        {
            return Ok(None);
        }
        let Ok(relative) = target.strip_prefix(resolved_root) else {
            return Ok(None);
        };
        return Ok(Some((vec![relative.to_path_buf()], target)));
    }
    if !meta.is_file() {
        return Ok(None);
    }
    if let Some(parent) = candidate.parent() {
        for sibling in siblings {
            let sibling_path = parent.join(sibling);
            let Ok(resolved_sibling) = fs::canonicalize(&sibling_path) else {
                if let Some(last) = looked.last_mut() {
                    *last = format!("{last} (missing required sibling `{sibling}`)");
                }
                return Ok(None);
            };
            if !resolved_sibling.starts_with(resolved_root)
                || !fs::metadata(&resolved_sibling).is_ok_and(|m| m.is_file())
            {
                if let Some(last) = looked.last_mut() {
                    *last = format!(
                        "{last} (required sibling `{sibling}` is not a regular file inside `{}`)",
                        resolved_root.display()
                    );
                }
                return Ok(None);
            }
        }
    }
    if let Some(resolved_parent) = resolved_exec.parent() {
        if let Some(reason) = check_program_venv(resolved_parent, resolved_root)? {
            if let Some(last) = looked.last_mut() {
                *last = format!("{last} ({reason})");
            }
            return Ok(None);
        }
    }
    // Keep the whole root directory so sibling helpers (e.g. codex-code-mode-host
    // or a Python venv) stay available inside the guest overlay.
    Ok(Some((vec![PathBuf::new()], candidate)))
}

/// Checks whether a Python virtualenv executable points outside
/// `resolved_root` (i.e. relies on the host's Python).
///
/// Returns `Ok(Some(reason))` when the layout should be skipped so another
/// `[[sandbox.program]]` candidate can be tried, or `Err` when reading
/// `pyvenv.cfg` fails unexpectedly.
fn check_program_venv(exec_dir: &Path, resolved_root: &Path) -> Result<Option<String>, String> {
    let Some(venv_dir) = exec_dir.parent() else {
        return Ok(None);
    };
    let pyvenv_cfg = venv_dir.join("pyvenv.cfg");
    if !fs::metadata(&pyvenv_cfg).is_ok_and(|meta| meta.is_file()) {
        return Ok(None);
    }
    for name in ["python", "python3"] {
        let interpreter = exec_dir.join(name);
        if fs::symlink_metadata(&interpreter).is_err() {
            continue;
        }
        let target = match fs::canonicalize(&interpreter) {
            Ok(target) => target,
            Err(error) => {
                return Ok(Some(format!(
                    "program venv interpreter `{}` could not be resolved: {error}",
                    interpreter.display()
                )));
            }
        };
        if !target.starts_with(resolved_root) {
            return Ok(Some(format!(
                "program venv interpreter `{}` resolves to `{}`, outside `{}` (host Python is not available inside the sandbox)",
                interpreter.display(),
                target.display(),
                resolved_root.display()
            )));
        }
    }
    let cfg_text = fs::read_to_string(&pyvenv_cfg).map_err(|error| {
        format!(
            "program venv `{}` could not be read: {error}",
            pyvenv_cfg.display()
        )
    })?;
    for line in cfg_text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "home" {
            continue;
        }
        let raw_home = Path::new(value.trim());
        let canonical_home =
            fs::canonicalize(raw_home).unwrap_or_else(|_missing| raw_home.to_path_buf());
        if !canonical_home.starts_with(resolved_root) {
            return Ok(Some(format!(
                "program venv `{}` uses host Python home `{}`, outside `{}` (host Python is not available inside the sandbox)",
                pyvenv_cfg.display(),
                raw_home.display(),
                resolved_root.display()
            )));
        }
    }
    Ok(None)
}

/// The note about a folder of `[sandbox] read` that does not go.
fn left_out(named: &Path, reason: &str) -> String {
    format!(
        "`[sandbox] read` names {}, which is left out: {reason}",
        named.display()
    )
}

/// Names what the walks of `parts` left out of the tool `name`.
fn say_left_out(name: &str, parts: &[Part], notes: &mut Vec<String>) {
    let mut left: Vec<&str> = parts
        .iter()
        .flat_map(|part| part.left_out.iter().map(String::as_str))
        .collect();
    // An added folder can hold what its tool holds too.
    let mut named = HashSet::new();
    left.retain(|entry| named.insert(*entry));
    if left.is_empty() {
        return;
    }
    let more = left.len().saturating_sub(MAX_NAMED);
    left.truncate(MAX_NAMED);
    let mut said = left.join(", ");
    if more > 0 {
        said = format!("{said} and {more} more");
    }
    notes.push(format!("not in the sandbox, of {name}: {said}"));
}

/// The doubled backstop of a part of `allowed`, capped by `budget`.
fn backstop_limit(budget: Option<Budget>, allowed: Duration) -> Duration {
    let doubled = allowed.saturating_mul(2);
    budget.map_or(doubled, |budget| budget.tools_cap(doubled))
}

/// Whether `budget` leaves no time for more tool work.
fn out_of_tools(budget: Option<Budget>) -> bool {
    budget.is_some_and(|budget| budget.tools_remaining().is_zero())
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

/// Removes what a failed write of the disk left, so that no half-written disk
/// is taken for a built one.
///
/// The disk itself and the file the provider wrote it under are removed: the
/// provider names the second one after the first, and the daemon owns the
/// directory both lie in.
fn remove_disk(directory: &Path, disk: &Path) {
    let Some(stem) = disk
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
    else {
        return;
    };
    for path in entries(directory).unwrap_or_default() {
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if !name.starts_with(stem.as_str()) {
            continue;
        }
        if let Err(error) = fs::remove_file(&path) {
            tracing::warn!(disk = %path.display(), %error, "the disk of a tool that failed is kept");
        }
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
        // What a create and a status read say of the tools stays: the notes of
        // what is left out, and the cached probe of what does not start.
        if named.contains(&path) || path.ends_with(NOTES) || path.ends_with(PROBE) {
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

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;

    #[test]
    fn rust_marks_only_extra_pinned_toolchain_as_pinned_disk() {
        let dir = pohunek_test_support::tempdir().expect("tempdir");
        let home = dir.path();
        let toolchains = home.join(".rustup/toolchains");
        fs::create_dir_all(toolchains.join("1.84.0-x86_64-unknown-linux-gnu"))
            .expect("create default toolchain");
        fs::create_dir_all(toolchains.join("1.80.0-x86_64-unknown-linux-gnu"))
            .expect("create pinned toolchain");
        fs::write(
            home.join(".rustup/settings.toml"),
            "default_toolchain = \"1.84.0-x86_64-unknown-linux-gnu\"\n",
        )
        .expect("write settings");

        let default = rust(home, None).expect("default rust source");
        assert!(!default.pinned);
        assert_eq!(default.disk_name(), "rust");

        let same_pin = rust(home, Some("1.84.0")).expect("same pin rust source");
        assert!(!same_pin.pinned);
        assert_eq!(same_pin.disk_name(), "rust");

        let extra_pin = rust(home, Some("1.80.0")).expect("extra pin rust source");
        assert!(extra_pin.pinned);
        assert_eq!(extra_pin.disk_name(), "rust-pinned");
        assert_eq!(extra_pin.name, "rust");
    }

    #[tokio::test(start_paused = true)]
    async fn added_folders_waits_one_part_deadline_not_backstop() {
        let dir = pohunek_test_support::tempdir().expect("tempdir");
        let stalled = dir.path().join("stalled");
        let host = SandboxHost::new(super::super::SandboxHostConfig {
            directory: dir.path().join("sandbox"),
            supervisor: dir.path().join("supervisor"),
            guest: dir.path().join("guest"),
            machine: super::super::MachineSize {
                cpus: 1,
                memory_mib: 512,
                disk_mib: 256,
            },
            idle_export_interval: Duration::from_mins(10),
            home: dir.path().join("home"),
            read: vec![stalled.clone()],
            create_budget: Duration::from_secs(60),
            part_deadline: Duration::from_secs(10),
            tool_spare_bytes: TOOL_SPARE_BYTES,
            host_root: dir.path().to_path_buf(),
            network: pohunek_sandbox::egress::Policy::default(),
            config_error: None,
        });
        let budget = host.start_budget();
        let start = tokio::time::Instant::now();
        let mut notes = Vec::new();
        let result = host
            .added_folders_with(&mut notes, Some(budget), |wait| {
                let stalled = stalled.clone();
                async move {
                    tokio::time::sleep(wait).await;
                    vec![(stalled, Found::Unanswered)]
                }
            })
            .await
            .expect("added_folders_with");
        assert_eq!(
            tokio::time::Instant::now().duration_since(start),
            Duration::from_secs(10)
        );
        assert_eq!(result, (Vec::new(), Vec::new()));
        assert_eq!(
            notes,
            vec![format!(
                "`[sandbox] read` names {}, which is left out: it was not read within 10 s",
                stalled.display()
            )]
        );
    }
}
