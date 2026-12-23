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

/// Files of the known tool folders that may hold a credential, below the home.
/// `*` stands for one component.
const EXCLUDED: &[&str] = &[
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".cargo/config.toml",
    ".cargo/config",
    ".nvm/versions/node/*/etc/npmrc",
    ".nvm/versions/node/*/.npmrc",
    ".bun/install/global/.npmrc",
    ".bun/install/global/bunfig.toml",
    ".local/share/uv/credentials",
    ".local/share/uv/tools/*/uv-receipt.toml",
];

/// One disk to be built: folders of the host, and of each the entries that go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Source {
    /// Names the disk and what is said about it.
    name: &'static str,
    /// Each folder and its entries; no entry means the whole folder.
    folders: Vec<(PathBuf, Vec<PathBuf>)>,
    /// Directories of programs.
    bins: Vec<PathBuf>,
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
    let mut added = Vec::new();
    for folder in read {
        match added_folder(home, private, folder)? {
            // 4. Two mounts over one path would share what is written there.
            Some(folder) if mounted(&found, &folder) => notes.push(format!(
                "`[sandbox] read` names {}, which a tool folder covers already",
                folder.display()
            )),
            Some(folder) => added.push(folder),
            // Not there on this host is no reason to start no session.
            None => notes.push(format!(
                "`[sandbox] read` names {}, which is not there",
                folder.display()
            )),
        }
    }
    if added.len() > MAX_TOOL_FOLDERS {
        return Err(format!(
            "`[sandbox] read` names more than {MAX_TOOL_FOLDERS} folders"
        ));
    }
    if !added.is_empty() {
        found.push(Source {
            name: "read",
            folders: added
                .into_iter()
                .map(|folder| (folder, Vec::new()))
                .collect(),
            bins: Vec::new(),
        });
    }
    Ok(found)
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

/// Whether `folder` is, holds or lies in a folder of `sources`.
fn mounted(sources: &[Source], folder: &Path) -> bool {
    sources
        .iter()
        .flat_map(|source| &source.folders)
        .any(|(top, _)| {
            let top = fs::canonicalize(top).unwrap_or_else(|_missing| top.clone());
            folder.starts_with(&top) || top.starts_with(folder)
        })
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

fn excluded(home: &Path, path: &Path) -> bool {
    // An added folder is named by its resolved path, a known one by the home's.
    let resolved = fs::canonicalize(home).ok();
    let Some(below) = std::iter::once(home)
        .chain(resolved.as_deref())
        .find_map(|home| path.strip_prefix(home).ok())
    else {
        return false;
    };
    EXCLUDED.iter().any(|pattern| {
        let pattern = Path::new(pattern);
        pattern.components().count() == below.components().count()
            && pattern
                .components()
                .zip(below.components())
                .all(|(wanted, part)| wanted.as_os_str() == "*" || wanted == part)
    })
}

/// Walks `source` and says what it holds now. `notes` takes what is left out.
///
/// `None` when the tool is left out as a whole.
pub(super) fn scan(home: &Path, source: &Source, notes: &mut Vec<String>) -> Option<Scanned> {
    let mut walk = Walk {
        home,
        tops: source.folders.iter().map(|(top, _)| top.clone()).collect(),
        hash: Sha256::new(),
        bytes: 0,
        entries: Vec::new(),
        left_out: Vec::new(),
    };
    for (index, (top, entries)) in source.folders.iter().enumerate() {
        walk.hash.update(top.as_os_str().as_encoded_bytes());
        let listed = if entries.is_empty() {
            vec![PathBuf::new()]
        } else {
            entries.clone()
        };
        for entry in listed {
            if let Err(error) = walk.visit(index, top, &entry) {
                notes.push(format!("{} is left out: {error}", source.name));
                return None;
            }
        }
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
    let text = |path: &PathBuf| path.to_str().map(str::to_owned);
    Some(Scanned {
        name: source.name,
        mounts: ToolFolders {
            folders: walk.tops.iter().filter_map(text).collect(),
            bins: source.bins.iter().filter_map(text).collect(),
        },
        digest: walk
            .hash
            .finalize()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .concat(),
        bytes: walk.bytes,
        entries: walk.entries,
        folders: walk.tops,
    })
}

struct Walk<'a> {
    home: &'a Path,
    tops: Vec<PathBuf>,
    hash: Sha256,
    bytes: u64,
    entries: Vec<(usize, PathBuf)>,
    left_out: Vec<String>,
}

impl Walk<'_> {
    fn visit(&mut self, folder: usize, top: &Path, entry: &Path) -> io::Result<()> {
        let path = top.join(entry);
        if excluded(self.home, &path) {
            return Ok(());
        }
        let metadata = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            metadata => metadata?,
        };
        let kind = metadata.file_type();
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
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
                    "it is above {MAX_TOOL_BYTES} bytes"
                )));
            }
            self.record(folder, entry, &metadata, &[]);
        } else if kind.is_dir() {
            self.record(folder, entry, &metadata, &[]);
            let mut names = fs::read_dir(&path)?
                .map(|child| Ok(child?.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            names.sort();
            for name in names {
                self.visit(folder, top, &entry.join(name))?;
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
        self.entries.push((folder, entry.to_path_buf()));
    }
}

/// Copies what `scanned` found into `staged`, folder `i` into its directory
/// `i`, keeping modes and links.
///
/// # Errors
///
/// Returns the error of a file that cannot be copied.
pub(super) fn stage(scanned: &Scanned, staged: &Path) -> io::Result<()> {
    fs::create_dir_all(staged)?;
    for (index, top) in scanned.folders.iter().enumerate() {
        let into = staged.join(index.to_string());
        fs::create_dir(&into)?;
        for (_, entry) in scanned
            .entries
            .iter()
            .filter(|(folder, _)| *folder == index)
        {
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
                fs::copy(&from, &to)?;
            }
        }
    }
    Ok(())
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
        let found = tokio::task::spawn_blocking(move || {
            let mut notes = Vec::new();
            let sources = sources(&home, pinned.as_deref(), &read, &private, &mut notes)?;
            let scanned: Vec<Scanned> = sources
                .iter()
                .filter_map(|source| scan(&home, source, &mut notes))
                .collect();
            Ok::<_, String>((scanned, notes))
        })
        .await;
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
            match self.tool_disk(images, &directory, scanned).await {
                Ok(disk) => disks.push(disk),
                Err(reason) => notes.push(format!("{name} is left out: {reason}")),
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
        let staged = directory.join(format!("{stem}.tree"));
        let copied = staged.clone();
        tokio::task::spawn_blocking(move || {
            remove_tree(&copied)?;
            stage(&scanned, &copied)
        })
        .await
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
            let size = git_blob(work, &["cat-file", "-s", &file]).await;
            let Some(size) = size.and_then(|size| size.trim().parse::<u64>().ok()) else {
                continue;
            };
            if size > MAX_SETTING_BYTES {
                return None;
            }
            return pinned_channel(&git_blob(work, &["cat-file", "blob", &file]).await?);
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
async fn git_blob(work: &Work, arguments: &[&str]) -> Option<String> {
    let output = super::seed::host_git(&work.git)
        .arg("-C")
        .arg(&work.repository)
        .args(arguments)
        .output()
        .await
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
