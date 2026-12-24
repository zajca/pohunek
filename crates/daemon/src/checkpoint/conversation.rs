//! The handler `jsonl-file-v1`: one JSON Lines conversation file and the
//! directory named after its reference.
//!
//! The declaration in the runtime package decides which files are read; the
//! reference is a plain identifier, so no other file below the config home can
//! be selected. The target derives the folder and file name itself. The
//! content is copied byte for byte; only a declared header `cwd` is replaced.
//!
//! The target never holds two files of one reference: a second copy in
//! another folder makes the runtime's resume by id fail, so an install is
//! refused while any copy exists.

// Rust guideline compliant 2026-12-22

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::Value;

use super::beneath::{Kind, Root};
use super::durable::persist_changed;
use super::manifest::{
    check_companion_path, ConversationPart, ConversationSection, PartRole, MAX_COMPANION_DEPTH,
    MAX_CONVERSATION_PARTS,
};
use super::staging::Area;
use super::{hash_reader, validate_id, ContentError};
use crate::agent::host::{
    FolderLayout, Transfer, JSONL_FILE_V1_HANDLER_ID, REFERENCE_PLACEHOLDER, TIMESTAMP_PLACEHOLDER,
};

/// Prefix of the staged part names.
const PART_PREFIX: &str = "conversation-";
/// Longest header line parsed: a first record that carries instructions.
const MAX_HEADER_BYTES: u64 = 4 * 1024 * 1024;
/// Longest folder name Claude Code forms from a path without shortening it.
const MAX_SLUG_UNITS: usize = 200;
/// Longest start time accepted from a header.
const MAX_TIMESTAMP_BYTES: usize = 40;
/// Length of `YYYY-MM-DDTHH:MM:SS`.
const SECONDS_LENGTH: usize = 19;
/// Mode of an installed file.
const FILE_MODE: u32 = 0o600;
/// Bytes copied per step.
const COPY_CHUNK: usize = 64 * 1024;

/// The part name of the conversation part at `index`.
pub(super) fn part_name(index: usize) -> String {
    format!("{PART_PREFIX}{index}")
}

fn refused(code: &'static str, detail: &str) -> ContentError {
    ContentError::refused(code, detail)
}

/// Whether `name` is a conversation file of `reference` under `transfer`.
fn matches_name(transfer: &Transfer, reference: &str, name: &str) -> bool {
    let template = transfer
        .file_name()
        .replace(REFERENCE_PLACEHOLDER, reference);
    match template.split_once(TIMESTAMP_PLACEHOLDER) {
        None => name == template,
        Some((prefix, suffix)) => name
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .is_some_and(|time| {
                !time.is_empty()
                    && time
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || b"-TZ".contains(&byte))
            }),
    }
}

/// The directories at the folder depth below `tree`, relative to it. Links
/// are not entered unless `follow`.
fn folders(tree: &Path, depth: usize, follow: bool) -> Result<Vec<PathBuf>, ContentError> {
    let mut level = vec![PathBuf::new()];
    for _ in 0..depth {
        let mut next = Vec::new();
        for folder in level {
            let entries = std::fs::read_dir(tree.join(&folder))
                .map_err(ContentError::io("list the conversation folders"))?;
            for entry in entries {
                let entry = entry.map_err(ContentError::io("list the conversation folders"))?;
                let relative = folder.join(entry.file_name());
                let metadata = if follow {
                    std::fs::metadata(tree.join(&relative))
                } else {
                    std::fs::symlink_metadata(tree.join(&relative))
                };
                if metadata.is_ok_and(|metadata| metadata.is_dir()) {
                    next.push(relative);
                }
            }
        }
        level = next;
    }
    level.sort();
    Ok(level)
}

/// The conversation files and companion directories of `reference` this host
/// holds.
///
/// # Errors
///
/// An I/O failure.
pub fn held_conversation(
    transfer: &Transfer,
    config_home: &Path,
    reference: &str,
) -> Result<Vec<PathBuf>, ContentError> {
    let tree = config_home.join(transfer.dir());
    if !tree.is_dir() {
        return Ok(Vec::new());
    }
    let (files, directories) = copies(transfer, &tree, reference, true)?;
    Ok(files
        .into_iter()
        .chain(directories)
        .map(|path| tree.join(path))
        .collect())
}

/// Every copy of `reference` below `tree`: conversation files and, when the
/// runtime has them, companion directories.
fn copies(
    transfer: &Transfer,
    tree: &Path,
    reference: &str,
    follow: bool,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), ContentError> {
    let mut files = Vec::new();
    let mut directories = Vec::new();
    for folder in folders(tree, transfer.folder().depth(), follow)? {
        let entries = std::fs::read_dir(tree.join(&folder))
            .map_err(ContentError::io("list a conversation folder"))?;
        for entry in entries {
            let entry = entry.map_err(ContentError::io("list a conversation folder"))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if matches_name(transfer, reference, &name) {
                files.push(folder.join(&name));
            } else if transfer.companions() && name == reference {
                directories.push(folder.join(&name));
            }
        }
    }
    Ok((files, directories))
}

fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_encoded_bytes()
}

/// Length, line count and digest of the complete lines of `file`.
fn complete_lines(file: File) -> Result<(u64, u64, String), ContentError> {
    use sha2::Digest as _;
    let mut reader = BufReader::new(file);
    let mut hasher = sha2::Sha256::new();
    let (mut length, mut records) = (0_u64, 0_u64);
    let mut line = Vec::new();
    loop {
        line.clear();
        reader
            .read_until(b'\n', &mut line)
            .map_err(ContentError::io("read the conversation"))?;
        if line.last() != Some(&b'\n') {
            return Ok((length, records, super::hex(&hasher.finalize())));
        }
        hasher.update(&line);
        length += line.len() as u64;
        records += 1;
    }
}

/// Stages the first `size` bytes of `file` as the part at `index`.
fn stage(
    area: &Area,
    index: usize,
    mut file: impl Read,
    size: u64,
    sha256: &str,
) -> Result<(), ContentError> {
    let mut writer = area.writer(&part_name(index), size, sha256, 0, None)?;
    let mut chunk = vec![0_u8; COPY_CHUNK];
    let mut left = size;
    while left > 0 {
        let wanted = usize::try_from(left).map_or(COPY_CHUNK, |left| left.min(COPY_CHUNK));
        let read = file
            .read(&mut chunk[..wanted])
            .map_err(ContentError::io("read the conversation"))?;
        if read == 0 {
            break;
        }
        writer.write(&chunk[..read])?;
        left -= read as u64;
    }
    writer.finish()
}

/// The companion files below `directory`, as paths relative to it.
fn companion_files(
    root: &Root,
    directory: &str,
    below: &str,
    found: &mut Vec<String>,
) -> Result<(), ContentError> {
    let listed = format!(
        "{directory}{}{below}",
        if below.is_empty() { "" } else { "/" }
    );
    let Some(names) = root.entries(listed.as_bytes())? else {
        return Ok(());
    };
    for name in names {
        let name = name
            .into_string()
            .map_err(|_not_utf8| refused("unsafe_path", "a companion name is not UTF-8"))?;
        let relative = if below.is_empty() {
            name
        } else {
            format!("{below}/{name}")
        };
        check_companion_path(&relative)?;
        match root.kind(format!("{directory}/{relative}").as_bytes())? {
            Some(Kind::File { .. }) => found.push(relative),
            Some(Kind::Directory) if relative.split('/').count() < MAX_COMPANION_DEPTH => {
                companion_files(root, directory, &relative, found)?;
            }
            _ => return Err(refused("unsafe_path", &relative)),
        }
        if found.len() >= MAX_CONVERSATION_PARTS {
            return Err(refused("limit_exceeded", "too many companion files"));
        }
    }
    Ok(())
}

/// Where the runtime's store holds the conversation `reference` below
/// `config_home`: its file, and the directory of its companion files.
///
/// # Errors
///
/// `missing_conversation` or `ambiguous_conversation`.
pub fn locate_conversation(
    transfer: &Transfer,
    config_home: &Path,
    reference: &str,
) -> Result<(PathBuf, Option<PathBuf>), ContentError> {
    validate_id(reference, "native reference")?;
    let tree = config_home.join(transfer.dir());
    let missing = || refused("missing_conversation", "no file holds the reference");
    if !tree.is_dir() {
        return Err(missing());
    }
    let (files, directories) = copies(transfer, &tree, reference, false)?;
    let [file] = files.as_slice() else {
        return Err(if files.is_empty() {
            missing()
        } else {
            refused("ambiguous_conversation", "several files hold the reference")
        });
    };
    let beside = file.parent().unwrap_or(Path::new("")).join(reference);
    let companions = directories.contains(&beside).then(|| tree.join(&beside));
    Ok((tree.join(file), companions))
}

/// Copies the conversation `reference` below `config_home` into parts.
///
/// The conversation file is taken up to its last complete line. Call it only
/// after the agent is stopped.
///
/// # Errors
///
/// `missing_conversation`, `ambiguous_conversation`, `unsafe_path` for a link
/// in the companion directory, or `limit_exceeded`.
pub fn export_conversation(
    transfer: &Transfer,
    config_home: &Path,
    reference: &str,
    area: &Area,
) -> Result<ConversationSection, ContentError> {
    validate_id(reference, "native reference")?;
    let tree = config_home.join(transfer.dir());
    let missing = || refused("missing_conversation", "no file holds the reference");
    if !tree.is_dir() {
        return Err(missing());
    }
    let (files, _) = copies(transfer, &tree, reference, false)?;
    let [file] = files.as_slice() else {
        return Err(if files.is_empty() {
            missing()
        } else {
            refused("ambiguous_conversation", "several files hold the reference")
        });
    };
    let root = Root::open(&tree)?;
    let (size, records, sha256) = complete_lines(root.open_file(path_bytes(file))?)?;
    if records == 0 {
        return Err(missing());
    }
    stage(area, 0, root.open_file(path_bytes(file))?, size, &sha256)?;
    let mut parts = vec![ConversationPart {
        role: PartRole::Conversation,
        path: None,
        size,
        sha256,
    }];

    let folder = file.parent().unwrap_or(Path::new(""));
    let directory = folder.join(reference);
    let directory = directory
        .to_str()
        .ok_or_else(|| refused("unsafe_path", "the folder name is not UTF-8"))?;
    let mut companions = Vec::new();
    if transfer.companions() && root.kind(directory.as_bytes())?.is_some() {
        if root.kind(directory.as_bytes())? != Some(Kind::Directory) {
            return Err(refused(
                "unsafe_path",
                "the companion path is not a directory",
            ));
        }
        companion_files(&root, directory, "", &mut companions)?;
    }
    for relative in companions {
        let source = format!("{directory}/{relative}");
        let (size, sha256) = hash_reader(root.open_file(source.as_bytes())?)
            .map_err(ContentError::io("read a companion file"))?;
        stage(
            area,
            parts.len(),
            root.open_file(source.as_bytes())?,
            size,
            &sha256,
        )?;
        parts.push(ConversationPart {
            role: PartRole::Companion,
            path: Some(relative),
            size,
            sha256,
        });
    }
    Ok(ConversationSection {
        handler: JSONL_FILE_V1_HANDLER_ID.to_owned(),
        reference: reference.to_owned(),
        records,
        parts,
    })
}

/// The first line of the file at `path`, without its newline.
fn header_line(path: &Path) -> Result<Vec<u8>, ContentError> {
    let file = File::open(path).map_err(ContentError::io("open the conversation"))?;
    let mut line = Vec::new();
    BufReader::new(file.take(MAX_HEADER_BYTES))
        .read_until(b'\n', &mut line)
        .map_err(ContentError::io("read the conversation"))?;
    if line.pop() != Some(b'\n') {
        return Err(refused("broken_conversation", "the header is incomplete"));
    }
    Ok(line)
}

/// The bytes of the string at `keys` in the JSON object `line`.
fn string_span(line: &[u8], keys: &[String]) -> Option<(std::ops::Range<usize>, String)> {
    let text = std::str::from_utf8(line).ok()?;
    let mut current = text;
    for key in keys {
        let object: BTreeMap<String, &RawValue> = serde_json::from_str(current).ok()?;
        current = object.get(key)?.get();
    }
    let value: String = serde_json::from_str(current).ok()?;
    // `current` borrows from `text`, so its address gives its offset.
    let start = current.as_ptr() as usize - text.as_ptr() as usize;
    Some((start..start + current.len(), value))
}

/// The folder Claude Code derives from `cwd`: every UTF-16 unit that is not an
/// ASCII letter or digit becomes `-`.
fn slug_folder(cwd: &str) -> Result<String, ContentError> {
    let folder: String = cwd
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    if folder.len() > MAX_SLUG_UNITS {
        // How Claude Code names the folder of a longer path is not verified.
        return Err(refused("cwd_too_long", "the worktree path is too long"));
    }
    Ok(folder)
}

/// The folder Pi derives from `cwd`.
fn pi_folder(cwd: &str) -> String {
    let stripped = cwd.strip_prefix(['/', '\\']).unwrap_or(cwd);
    format!("--{}--", stripped.replace(['/', '\\', ':'], "-"))
}

fn check_timestamp(time: &str) -> Result<(), ContentError> {
    let shaped = time.len() >= SECONDS_LENGTH
        && time.len() <= MAX_TIMESTAMP_BYTES
        && time.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            10 => byte == b'T',
            13 | 16 => byte == b':',
            _ if index < SECONDS_LENGTH => byte.is_ascii_digit(),
            _ => byte.is_ascii_digit() || b".Z".contains(&byte),
        });
    if shaped {
        Ok(())
    } else {
        Err(refused(
            "broken_conversation",
            "the start time is malformed",
        ))
    }
}

/// The path of the conversation file below the runtime's tree.
fn target_path(
    transfer: &Transfer,
    reference: &str,
    cwd: &str,
    header: &[u8],
) -> Result<PathBuf, ContentError> {
    let time = match transfer.timestamp_path() {
        Some(path) => {
            let (_, time) = string_span(header, path.keys())
                .ok_or_else(|| refused("broken_conversation", "the header has no start time"))?;
            check_timestamp(&time)?;
            Some(time)
        }
        None => None,
    };
    let folder = match transfer.folder() {
        FolderLayout::CwdSlugV1 => PathBuf::from(slug_folder(cwd)?),
        FolderLayout::PiCwdV1 => PathBuf::from(pi_folder(cwd)),
        FolderLayout::DateV1 => {
            let time = time.as_deref().unwrap_or_default();
            // `check_timestamp` fixed the shape of the first ten bytes.
            [&time[..4], &time[5..7], &time[8..10]].iter().collect()
        }
    };
    let mut name = transfer
        .file_name()
        .replace(REFERENCE_PLACEHOLDER, reference);
    if let Some(time) = time {
        let time = match transfer.folder() {
            FolderLayout::DateV1 => time[..SECONDS_LENGTH].replace(':', "-"),
            FolderLayout::CwdSlugV1 | FolderLayout::PiCwdV1 => time.replace([':', '.'], "-"),
        };
        name = name.replace(TIMESTAMP_PLACEHOLDER, &time);
    }
    Ok(folder.join(name))
}

/// The files and directories an install created. Dropping it keeps them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledConversation {
    tree: PathBuf,
    /// The conversation file.
    pub file: PathBuf,
    files: Vec<Vec<u8>>,
    directories: Vec<Vec<u8>>,
}

impl InstalledConversation {
    /// Removes what the install created.
    ///
    /// # Errors
    ///
    /// An I/O failure.
    pub fn undo(&self) -> Result<(), ContentError> {
        if !self.tree.exists() {
            return Ok(());
        }
        let root = Root::open(&self.tree)?;
        for file in &self.files {
            root.remove_file(file)?;
        }
        let mut directories: Vec<&Vec<u8>> = self.directories.iter().collect();
        directories.sort();
        for directory in directories.into_iter().rev() {
            root.remove_empty_directory(directory)?;
        }
        Ok(())
    }
}

/// Checks the parts before anything is written: the handler, the digests, the
/// record count, the last record and the reference.
fn check_parts(
    transfer: &Transfer,
    section: &ConversationSection,
    area: &Area,
) -> Result<Vec<PathBuf>, ContentError> {
    validate_id(&section.reference, "native reference")?;
    if section.handler != JSONL_FILE_V1_HANDLER_ID {
        return Err(refused("unknown_handler", "the handler is not supported"));
    }
    if !transfer.companions() && section.parts.len() > 1 {
        return Err(refused(
            "invalid_manifest",
            "the runtime has no companion files",
        ));
    }
    let staged = section
        .parts
        .iter()
        .enumerate()
        .map(|(index, part)| area.part(&part_name(index), part.size, &part.sha256))
        .collect::<Result<Vec<_>, _>>()?;
    let conversation = staged
        .first()
        .ok_or_else(|| refused("invalid_manifest", "there is no conversation part"))?;
    check_records(transfer, section, conversation)?;
    Ok(staged)
}

fn check_records(
    transfer: &Transfer,
    section: &ConversationSection,
    path: &Path,
) -> Result<(), ContentError> {
    let broken = |detail| refused("broken_conversation", detail);
    let file = File::open(path).map_err(ContentError::io("open the conversation"))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut last = Vec::new();
    let mut records = 0_u64;
    let mut identified = false;
    loop {
        line.clear();
        reader
            .read_until(b'\n', &mut line)
            .map_err(ContentError::io("read the conversation"))?;
        if line.is_empty() {
            break;
        }
        if line.pop() != Some(b'\n') {
            return Err(broken("the last record is incomplete"));
        }
        records += 1;
        if !identified {
            if let Some((_, id)) = string_span(&line, transfer.id_path().keys()) {
                if id != section.reference {
                    return Err(broken("it belongs to another reference"));
                }
                identified = true;
            }
        }
        std::mem::swap(&mut last, &mut line);
    }
    if records != section.records {
        return Err(broken("the record count differs"));
    }
    if serde_json::from_slice::<Value>(&last).is_err() {
        return Err(broken("the last record is not JSON"));
    }
    if !identified {
        return Err(broken("no record names the reference"));
    }
    Ok(())
}

/// Puts the conversation where the runtime started in `cwd` reads it.
///
/// `cwd` is the existing worktree the session will run in.
///
/// # Errors
///
/// `conversation_exists` while the host holds any copy of the reference,
/// `broken_conversation`, `digest_mismatch`, `missing_part`, `unsafe_path` or
/// `cwd_too_long`; nothing created by the call stays.
pub fn install_conversation(
    transfer: &Transfer,
    config_home: &Path,
    cwd: &Path,
    section: &ConversationSection,
    area: &Area,
) -> Result<InstalledConversation, ContentError> {
    install_conversation_journaled(transfer, config_home, cwd, section, area, &mut |_plan| {
        Ok(())
    })
}

/// [`install_conversation`] that hands what it is about to create to
/// `journal` before the first file.
///
/// # Errors
///
/// The [`install_conversation`] errors and the error of `journal`.
pub fn install_conversation_journaled(
    transfer: &Transfer,
    config_home: &Path,
    cwd: &Path,
    section: &ConversationSection,
    area: &Area,
    journal: &mut dyn FnMut(&InstalledConversation) -> Result<(), ContentError>,
) -> Result<InstalledConversation, ContentError> {
    let staged = check_parts(transfer, section, area)?;
    let cwd = std::fs::canonicalize(cwd).map_err(ContentError::io("resolve the worktree"))?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| refused("unsafe_path", "the worktree path is not UTF-8"))?;
    let mut header = header_line(&staged[0])?;
    let relative = target_path(transfer, &section.reference, cwd, &header)?;
    let skipped = header.len() + 1;
    if let Some(path) = transfer.cwd_header() {
        let (span, _) = string_span(&header, path.keys())
            .ok_or_else(|| refused("broken_conversation", "the header has no cwd"))?;
        let value = Value::String(cwd.to_owned()).to_string();
        header.splice(span, value.into_bytes());
    }

    let tree = config_home.join(transfer.dir());
    std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
        .create(&tree)
        .map_err(ContentError::io("create the conversation tree"))?;
    let (files, directories) = copies(transfer, &tree, &section.reference, true)?;
    if !files.is_empty() || !directories.is_empty() {
        return Err(refused(
            "conversation_exists",
            "this host already holds the reference",
        ));
    }

    let installed = planned(&tree, &section.reference, &relative, section)?;
    journal(&installed)?;
    let written = write_parts(
        &installed.tree,
        section,
        &staged,
        &relative,
        &header,
        skipped,
    )
    // The directories made for them reach the disk too.
    .and_then(|()| persist_changed(&installed.tree, installed.files.iter().map(Vec::as_slice)));
    match written {
        Ok(()) => Ok(installed),
        Err(error) => {
            if let Err(undo) = installed.undo() {
                tracing::warn!(error = %undo, "removing a failed conversation install failed");
            }
            Err(error)
        }
    }
}

/// The path of a part below the conversation tree.
fn part_path(
    relative: &Path,
    reference: &str,
    companion: Option<&str>,
) -> Result<PathBuf, ContentError> {
    Ok(match companion {
        None => relative.to_path_buf(),
        Some(companion) => {
            check_companion_path(companion)?;
            relative
                .parent()
                .unwrap_or(Path::new(""))
                .join(reference)
                .join(companion)
        }
    })
}

/// Every file and directory an install creates below `tree`.
fn planned(
    tree: &Path,
    reference: &str,
    relative: &Path,
    section: &ConversationSection,
) -> Result<InstalledConversation, ContentError> {
    let mut files = Vec::new();
    let mut directories = std::collections::BTreeSet::new();
    for part in &section.parts {
        let path = part_path(relative, reference, part.path.as_deref())?;
        for directory in path.ancestors().skip(1) {
            if !directory.as_os_str().is_empty() && !tree.join(directory).is_dir() {
                directories.insert(path_bytes(directory).to_vec());
            }
        }
        files.push(path_bytes(&path).to_vec());
    }
    Ok(InstalledConversation {
        tree: tree.to_path_buf(),
        file: tree.join(relative),
        files,
        directories: directories.into_iter().collect(),
    })
}

fn write_parts(
    tree: &Path,
    section: &ConversationSection,
    staged: &[PathBuf],
    relative: &Path,
    header: &[u8],
    skipped: usize,
) -> Result<(), ContentError> {
    let root = Root::open(tree)?;
    let mut created = Vec::new();
    for (index, (part, source)) in section.parts.iter().zip(staged).enumerate() {
        let path = part_path(relative, &section.reference, part.path.as_deref())?;
        let mut target = root.create_file(path_bytes(&path), FILE_MODE, &mut created)?;
        let mut source = File::open(source).map_err(ContentError::io("open a staged part"))?;
        if index == 0 {
            std::io::copy(&mut (&source).take(skipped as u64), &mut std::io::sink())
                .map_err(ContentError::io("read a staged part"))?;
            target
                .write_all(header)
                .and_then(|()| target.write_all(b"\n"))
                .map_err(ContentError::io("write the conversation"))?;
        }
        std::io::copy(&mut source, &mut target)
            .and_then(|_| target.sync_all())
            .map_err(ContentError::io("write the conversation"))?;
    }
    Ok(())
}
