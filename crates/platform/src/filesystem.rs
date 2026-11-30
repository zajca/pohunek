//! Provides owner-private, descriptor-relative filesystem operations.

use rustix::fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags, Stat};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

// Rust guideline compliant 2026-09-29

/// Permission and special-mode bits reported by `stat`.
const MODE_MASK: u32 = 0o7777;
/// Bounded attempts for collision-resistant internal staging names.
const STAGING_NAME_ATTEMPTS: usize = 16;
/// Random bytes encoded in internal staging names.
const STAGING_RANDOM_BYTES: usize = 8;
// Socket path validation measures staged binds by this suffix length.
const _: () = assert!(STAGING_RANDOM_BYTES * 2 == pohunek_paths::STAGED_SOCKET_SUFFIX_CHARS);
/// Link counts a validated regular file may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Links {
    /// Exactly one name, so the entry cannot be reached through another path.
    Named,
    /// One name, or none when a rename over the name unlinked the inode after
    /// it was looked up or opened by that name.
    MayBeUnlinked,
}

/// Points inside trusted regular-file opens where tests replace the file, to hit
/// the rename windows deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadStage {
    /// After the name is inspected, before it is opened.
    BeforeOpen,
    /// After the name is opened, before the descriptor is validated.
    BeforeValidate,
}

/// A filesystem operation result.
pub type FsResult<T> = Result<T, FsError>;

/// A filesystem entry type accepted by trusted operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EntryKind {
    /// A regular file.
    RegularFile,
    /// A directory.
    Directory,
    /// A Unix-domain socket.
    Socket,
    /// A symbolic link inspected without following its target.
    Symlink,
}

impl EntryKind {
    fn matches(self, actual: FileType) -> bool {
        matches!(
            (self, actual),
            (Self::RegularFile, FileType::RegularFile)
                | (Self::Directory, FileType::Directory)
                | (Self::Socket, FileType::Socket)
                | (Self::Symlink, FileType::Symlink)
        )
    }
}

/// Stable identity captured from a trusted filesystem entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryIdentity {
    device: u64,
    inode: u64,
    kind: EntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryGeneration {
    identity: EntryIdentity,
    size: i128,
    change_seconds: i128,
    change_nanoseconds: i128,
}

impl EntryIdentity {
    /// Returns the device number containing this entry.
    #[must_use]
    pub fn device(self) -> u64 {
        self.device
    }

    /// Returns the inode number of this entry.
    #[must_use]
    pub fn inode(self) -> u64 {
        self.inode
    }

    /// Returns the validated entry type.
    #[must_use]
    pub fn kind(self) -> EntryKind {
        self.kind
    }
}

/// The result of an atomic move that cannot replace its destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MoveOutcome {
    /// The source was moved.
    Moved,
    /// The destination already existed and neither entry was changed.
    DestinationExists,
}

/// The result of removing an inode-bound staged entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemoveOutcome {
    /// The staged entry was removed and its directory was synchronized.
    Removed,
    /// The staged name no longer existed.
    Missing,
    /// The staged name referred to a different inode and was preserved.
    IdentityChanged,
}

/// The result of removing an empty child directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EmptyRemoval {
    /// The empty directory was removed.
    Removed,
    /// The name no longer existed.
    Missing,
    /// The directory holds entries and was left in place.
    NotEmpty,
}

/// The result of moving an entry to an inode-bound staging name.
#[derive(Debug)]
#[non_exhaustive]
pub enum StageOutcome {
    /// The expected inode is retained under the staging name.
    Staged(StagedEntry),
    /// The source name did not exist.
    Missing,
    /// The staging name already existed and neither entry was changed.
    DestinationExists,
    /// The source identity changed before staging and was preserved.
    IdentityChanged,
}

/// A failure from a trusted filesystem operation.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FsError {
    /// An operation requiring an absolute path received another path form.
    #[error("trusted directory path is not a normalized absolute path: {path}", path = .path.display())]
    InvalidAbsolutePath {
        /// The rejected path.
        path: PathBuf,
    },
    /// A descriptor-relative operation received more than one path component.
    #[error("trusted filesystem name is not one normal path component: {name:?}")]
    InvalidComponent {
        /// The rejected name.
        name: OsString,
    },
    /// A requested mode contained bits outside Unix permission and special bits.
    #[error("trusted filesystem mode {mode:#o} contains unsupported bits")]
    InvalidMode {
        /// The rejected raw mode.
        mode: u32,
    },
    /// A bounded read encountered more bytes than its configured limit.
    #[error("trusted file exceeds the {max_bytes}-byte read limit: {path}", path = .path.display())]
    FileTooLarge {
        /// The rejected file.
        path: PathBuf,
        /// Maximum accepted byte count.
        max_bytes: usize,
    },
    /// An entry had a different filesystem type than required.
    #[error("trusted entry has type {actual}, expected {expected:?}: {path}", path = .path.display())]
    UnsafeType {
        /// The inspected entry.
        path: PathBuf,
        /// The required entry type.
        expected: EntryKind,
        /// A stable description of the actual entry type.
        actual: &'static str,
    },
    /// An entry was not owned by the effective user.
    #[error("trusted entry is owned by uid {actual}, expected uid {expected}: {path}", path = .path.display())]
    UnsafeOwner {
        /// The inspected entry.
        path: PathBuf,
        /// The reported owner.
        actual: u32,
        /// The required effective owner.
        expected: u32,
    },
    /// An entry did not have the exact required mode.
    #[error("trusted entry has mode {actual:#o}, expected {expected:#o}: {path}", path = .path.display())]
    UnsafeMode {
        /// The inspected entry.
        path: PathBuf,
        /// The reported permission and special bits.
        actual: u32,
        /// The required permission and special bits.
        expected: u32,
    },
    /// A macOS extended ACL could grant access beyond the private mode bits.
    #[error("trusted entry has an unsafe extended ACL: {path}", path = .path.display())]
    UnsafeAcl {
        /// The rejected entry.
        path: PathBuf,
    },
    /// An entry's link count could not establish the required binding.
    #[error("trusted entry has unsafe link count {actual}: {path}", path = .path.display())]
    UnsafeLinkCount {
        /// The inspected entry.
        path: PathBuf,
        /// The reported hard-link count.
        actual: u64,
    },
    /// Another process holds the descriptor-bound advisory lock.
    #[error("trusted filesystem lock is already held: {path}", path = .path.display())]
    LockContended {
        /// The lock marker path.
        path: PathBuf,
    },
    /// The platform or filesystem cannot provide atomic no-replace rename.
    #[error("atomic no-replace move is unsupported for {path}", path = .path.display())]
    AtomicMoveUnsupported {
        /// The move destination.
        path: PathBuf,
        /// The operating-system error.
        #[source]
        source: io::Error,
    },
    /// A recovery move could not restore its original name.
    #[error("staged entry could not be restored because its original name is occupied: {path}", path = .path.display())]
    RecoveryConflict {
        /// The occupied original path.
        path: PathBuf,
    },
    /// Staging committed and recovery could not restore the original name.
    #[error("staged entry recovery is required at {path}: {source}", path = .path.display())]
    StagedRecoveryRequired {
        /// The last known path naming the staged entry.
        path: PathBuf,
        /// The failure that occurred after the staging rename committed.
        #[source]
        source: Box<FsError>,
    },
    /// A pathname stopped referring to the expected inode.
    #[error("trusted entry identity changed during operation: {path}", path = .path.display())]
    IdentityChanged {
        /// The changed pathname.
        path: PathBuf,
    },
    /// A mutation committed, but its containing directory could not be synchronized.
    #[error("{operation} committed but durability is uncertain for {path}: {source}", path = .path.display())]
    CommittedDurabilityUncertain {
        /// The operation whose namespace mutation committed.
        operation: &'static str,
        /// The committed entry path.
        path: PathBuf,
        /// The synchronization failure.
        #[source]
        source: io::Error,
    },
    /// An operating-system operation failed before its mutation committed.
    #[error("failed to {operation} at {path}: {source}", path = .path.display())]
    Io {
        /// The failed operation.
        operation: &'static str,
        /// The affected path.
        path: PathBuf,
        /// The operating-system error.
        #[source]
        source: io::Error,
    },
}

impl FsError {
    /// The location where an entry the failed operation was moving actually
    /// remains, when the error knows it.
    #[must_use]
    pub fn recovery_path(&self) -> Option<&Path> {
        match self {
            Self::StagedRecoveryRequired { path, .. } => Some(path),
            _ => None,
        }
    }

    /// Returns the underlying I/O kind when this failure came from the OS.
    #[must_use]
    pub fn io_kind(&self) -> Option<io::ErrorKind> {
        match self {
            Self::Io { source, .. }
            | Self::CommittedDurabilityUncertain { source, .. }
            | Self::AtomicMoveUnsupported { source, .. } => Some(source.kind()),
            _ => None,
        }
    }

    /// Returns the underlying raw operating-system error when available.
    #[must_use]
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io { source, .. }
            | Self::CommittedDurabilityUncertain { source, .. }
            | Self::AtomicMoveUnsupported { source, .. } => source.raw_os_error(),
            _ => None,
        }
    }
}

/// A failure while atomically replacing one file.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AtomicReplaceError {
    /// The destination was not changed.
    #[error("atomic replacement failed before commit: {0}")]
    BeforeCommit(#[source] FsError),
    /// Rename committed, but the containing directory was not durably synchronized.
    #[error("atomic replacement committed but durability is uncertain: {0}")]
    CommittedDurabilityUncertain(#[source] FsError),
}

/// What a displacing replacement requires of its destination.
#[derive(Debug, Clone, Copy)]
pub enum DestinationExpectation<'a> {
    /// Displace whatever regular file is there, if any.
    Any,
    /// The destination must not exist.
    Absent,
    /// The destination must be exactly this inode with exactly this mode and
    /// content, checked on the moved-aside inode itself.
    Exact {
        /// The inode the caller decided about.
        identity: EntryIdentity,
        /// The mode the caller observed.
        mode: u32,
        /// The complete content the caller observed.
        content: &'a [u8],
    },
}

/// The result of a displacing replacement that activated the new file.
#[derive(Debug)]
pub struct ReplacedFile {
    /// The original, still quarantined; `None` when nothing was displaced.
    pub displaced: Option<StagedEntry>,
    /// The identity of the file that was activated, taken from the descriptor
    /// that wrote it before the rename, never re-read from the path.
    pub written: EntryIdentity,
}

/// A failure while replacing a file by displacing the original.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DisplacingReplaceError {
    /// The destination was left exactly as found.
    #[error("replacement failed before commit; the destination is unchanged: {0}")]
    BeforeCommit(#[source] FsError),
    /// The new file is active, but directory durability is uncertain.
    #[error("replacement committed but durability is uncertain: {source}")]
    CommittedDurabilityUncertain {
        /// The synchronization failure.
        #[source]
        source: FsError,
        /// The original, still held under its quarantine name.
        displaced: Option<Box<StagedEntry>>,
        /// The identity of the file that was activated.
        written: EntryIdentity,
    },
    /// The original could not be moved back and remains quarantined.
    #[error("replacement failed and the original is quarantined at {}: {source}", quarantine.display())]
    RecoveryRequired {
        /// Where the original now lives.
        quarantine: PathBuf,
        /// Why it could not be restored.
        #[source]
        source: FsError,
    },
}

/// A failure while moving an inode-bound staged entry.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StagedMoveError {
    /// The destination was unchanged and the entry was restored to its staging name.
    #[error("staged move failed before commit: {0}")]
    BeforeCommit(#[source] FsError),
    /// The entry reached the destination, but final validation or durability failed.
    #[error("staged move committed at {}: {source}", path.display())]
    Committed {
        /// The current path naming the moved entry.
        path: PathBuf,
        /// The failure observed after the namespace commit.
        #[source]
        source: FsError,
    },
    /// Recovery could not restore the entry to its tracked staging name.
    #[error("staged move recovery failed with the entry at {}: {source}", path.display())]
    RecoveryRequired {
        /// The last known path naming the staged entry.
        path: PathBuf,
        /// The recovery failure.
        #[source]
        source: FsError,
    },
}

/// A validated owner-private directory retained by descriptor.
#[derive(Debug)]
pub struct TrustedDir {
    path: PathBuf,
    file: File,
}

/// A descriptor-bound exclusive advisory lock.
#[derive(Debug)]
pub struct AdvisoryLock {
    _marker: HeldFlock,
    _directory: HeldFlock,
}

/// How a [`FileLock`] shares its lock file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    /// Any number of shared holders at once, and no exclusive one.
    Shared,
    /// One holder, and no shared one.
    Exclusive,
}

/// A descriptor-bound advisory lock on one lock file, released on drop.
///
/// Unlike [`AdvisoryLock`] it takes no directory lock, so it can be held
/// beside an [`AdvisoryLock`] of the same directory and shared among
/// holders.
#[derive(Debug)]
pub struct FileLock {
    _file: HeldFlock,
}

#[cfg(test)]
impl FileLock {
    /// A duplicate sharing this lock's open file description, as a forked
    /// child's inherited copy does until it execs.
    #[expect(
        clippy::used_underscore_binding,
        reason = "the fields exist only to hold the lock; tests duplicate them"
    )]
    fn inherited_copy(&self) -> File {
        self._file.0.try_clone().expect("duplicate lock descriptor")
    }
}

#[cfg(test)]
impl AdvisoryLock {
    /// Duplicates of the marker and directory descriptors.
    #[expect(
        clippy::used_underscore_binding,
        reason = "the fields exist only to hold the lock; tests duplicate them"
    )]
    fn inherited_copies(&self) -> (File, File) {
        (
            self._marker
                .0
                .try_clone()
                .expect("duplicate marker descriptor"),
            self._directory
                .0
                .try_clone()
                .expect("duplicate directory descriptor"),
        )
    }
}

/// A descriptor whose `flock` is released explicitly when it is dropped.
///
/// An advisory lock belongs to the open file description, and a forked child
/// holds a copy of the descriptor until it execs. Closing only this
/// descriptor would therefore keep the lock held for as long as any child is
/// between `fork` and `exec`, so the drop unlocks the description first. A
/// failed unlock leaves the close, which still releases the lock once every
/// copy is gone. Constructing the guard before validation makes every error
/// path release the lock as well.
#[derive(Debug)]
struct HeldFlock(File);

impl Drop for HeldFlock {
    fn drop(&mut self) {
        let _ = fs::flock(&self.0, FlockOperation::Unlock);
    }
}

/// An entry moved aside and bound to its original inode identity.
#[derive(Debug)]
pub struct StagedEntry {
    directory: File,
    directory_path: PathBuf,
    name: OsString,
    identity: EntryIdentity,
    generation: EntryGeneration,
    entry_directory: Option<File>,
}

impl TrustedDir {
    /// Returns the diagnostic absolute path associated with the retained descriptor.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Duplicates the retained directory descriptor for a specialized trusted
    /// operation that cannot be expressed by the higher-level API.
    ///
    /// The duplicate remains bound to the already validated directory inode;
    /// callers must continue to perform all child operations descriptor-relatively.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the descriptor cannot be duplicated.
    pub fn try_clone_descriptor(&self) -> FsResult<File> {
        self.file.try_clone().map_err(|source| {
            io_error("duplicate trusted directory descriptor", &self.path, source)
        })
    }

    /// Opens and validates an existing absolute directory without following symlinks.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the path is invalid, unsafe, or cannot be opened.
    pub fn open_absolute(path: impl AsRef<Path>, mode: u32) -> FsResult<Self> {
        Self::open_absolute_inner(path.as_ref(), mode, false)
    }

    /// Opens an existing absolute directory owned by the effective user and
    /// rejects caller-selected unsafe mode bits.
    ///
    /// This is intended for externally managed owner configuration roots that
    /// may legitimately be owner-readable by other accounts while remaining
    /// non-writable to them. Pohunek-owned roots should use [`Self::open_absolute`]
    /// with an exact private mode instead.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the path, owner, type, link count, or mode is unsafe.
    pub fn open_absolute_owner_safe(
        path: impl AsRef<Path>,
        forbidden_mode_bits: u32,
    ) -> FsResult<Self> {
        validate_mode(forbidden_mode_bits)?;
        let path = path.as_ref();
        let components = absolute_components(path)?;
        let root_fd = fs::open(
            Path::new("/"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|source| io_error("open filesystem root", Path::new("/"), source))?;
        let mut directory = Self {
            path: PathBuf::from("/"),
            file: File::from(root_fd),
        };
        let root_stat = fs::fstat(&directory.file)
            .map_err(|source| io_error("inspect filesystem root", Path::new("/"), source))?;
        let system_uid = stat_uid(&root_stat);
        let effective_uid = rustix::process::geteuid().as_raw();
        for component in components {
            directory = directory.open_child_inner(component, 0o700, false, false)?;
            validate_ancestor(
                &directory.file,
                &directory.path,
                0o700,
                effective_uid,
                system_uid,
                None,
            )?;
        }
        let stat = fs::fstat(&directory.file)
            .map_err(|source| io_error("inspect owner-safe directory", &directory.path, source))?;
        let actual = stat_mode(&stat);
        if actual & forbidden_mode_bits != 0 {
            return Err(FsError::UnsafeMode {
                path: directory.path,
                actual,
                expected: actual & !forbidden_mode_bits,
            });
        }
        validate_stat(&stat, &directory.path, EntryKind::Directory, None)?;
        validate_private_acl(&directory.file, &directory.path)?;
        Ok(directory)
    }

    /// Opens an existing absolute directory and validates it as an ancestor
    /// under which [`Self::open_or_create_absolute`] would create children,
    /// without creating anything.
    ///
    /// Every component, the final one included, is opened without following
    /// symlinks and must pass the ancestor policy: an effective-user-owned
    /// directory must not be group- or world-writable, and a system-owned one
    /// must be sticky or non-writable. A read-only diagnostic uses this to tell
    /// whether startup could create a missing directory below `path`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the path is invalid, missing, or unsafe.
    pub fn open_absolute_ancestor(path: impl AsRef<Path>) -> FsResult<Self> {
        Self::open_absolute_ancestor_inner(path.as_ref(), None)
    }

    /// Validates an executable-lookup directory like [`Self::open_absolute_ancestor`],
    /// except that an effective-user-owned component may be group-writable when
    /// its group is the one the lookup policy accepts.
    ///
    /// Only the executable-lookup policy of `shell_env` and
    /// [`Self::open_absolute_executable_dir_ancestor`] call this. The group
    /// comes from [`crate::shell_env::lookup_admin_group`]: macOS `admin` (gid
    /// 80) for a process that is not root, otherwise none. The group write is
    /// never accepted for another group, for others, or for a system-owned
    /// component. Every other caller keeps the strict policy of
    /// [`Self::open_absolute_ancestor`].
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the path is invalid, missing, or unsafe.
    pub(crate) fn open_absolute_lookup_ancestor(path: impl AsRef<Path>) -> FsResult<Self> {
        Self::open_absolute_ancestor_inner(path.as_ref(), crate::shell_env::lookup_admin_group())
    }

    /// Validates the directory that holds the running executable with the
    /// executable-lookup ancestor policy: an effective-user-owned component may be
    /// group-writable when its group is macOS `admin`.
    ///
    /// Callers pass only that directory, to read a file whose integrity cannot
    /// exceed the executable's own: whoever can rewrite such a file through a
    /// group-writable ancestor can replace the executable through the same
    /// ancestor. This is the second and last caller of the lookup policy; every
    /// other check keeps the strict [`Self::open_absolute_ancestor`].
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the path is invalid, missing, or unsafe.
    pub fn open_absolute_executable_dir_ancestor(path: impl AsRef<Path>) -> FsResult<Self> {
        Self::open_absolute_lookup_ancestor(path)
    }

    fn open_absolute_ancestor_inner(path: &Path, admin_group: Option<u32>) -> FsResult<Self> {
        let components = absolute_components(path)?;
        let root_fd = fs::open(
            Path::new("/"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|source| io_error("open filesystem root", Path::new("/"), source))?;
        let mut directory = Self {
            path: PathBuf::from("/"),
            file: File::from(root_fd),
        };
        let root_stat = fs::fstat(&directory.file)
            .map_err(|source| io_error("inspect filesystem root", Path::new("/"), source))?;
        let system_uid = stat_uid(&root_stat);
        let effective_uid = rustix::process::geteuid().as_raw();
        for component in components {
            directory = directory.open_child_inner(component, 0o700, false, false)?;
            validate_ancestor(
                &directory.file,
                &directory.path,
                0o700,
                effective_uid,
                system_uid,
                admin_group,
            )?;
        }
        Ok(directory)
    }

    /// Opens or creates and validates an absolute directory without following symlinks.
    ///
    /// Missing path components and the final directory use exact `mode`. Existing
    /// effective-user-owned ancestors must not be group/world-writable; system
    /// ancestors must be non-writable or sticky.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the path is invalid, unsafe, or cannot be created.
    pub fn open_or_create_absolute(path: impl AsRef<Path>, mode: u32) -> FsResult<Self> {
        Self::open_absolute_inner(path.as_ref(), mode, true)
    }

    /// Opens and validates one existing child directory without following symlinks.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the name is invalid or the child is unsafe.
    pub fn open_child(&self, name: impl AsRef<OsStr>, mode: u32) -> FsResult<Self> {
        self.open_child_inner(name.as_ref(), mode, false, true)
    }

    /// Opens an existing owner-managed child directory while rejecting selected
    /// unsafe mode bits.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the child is missing, replaced, foreign-owned,
    /// or has any forbidden mode bit.
    pub fn open_child_owner_safe(
        &self,
        name: impl AsRef<OsStr>,
        forbidden_mode_bits: u32,
    ) -> FsResult<Self> {
        validate_mode(forbidden_mode_bits)?;
        let child = self.open_child_inner(name.as_ref(), 0o700, false, false)?;
        let stat = fs::fstat(&child.file).map_err(|source| {
            io_error("inspect owner-safe child directory", &child.path, source)
        })?;
        validate_stat(&stat, &child.path, EntryKind::Directory, None)?;
        validate_private_acl(&child.file, &child.path)?;
        let actual = stat_mode(&stat);
        if actual & forbidden_mode_bits != 0 {
            return Err(FsError::UnsafeMode {
                path: child.path,
                actual,
                expected: actual & !forbidden_mode_bits,
            });
        }
        Ok(child)
    }

    /// Opens or creates and validates one child directory without following symlinks.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the name is invalid or the child is unsafe.
    pub fn open_or_create_child(&self, name: impl AsRef<OsStr>, mode: u32) -> FsResult<Self> {
        self.open_child_inner(name.as_ref(), mode, true, true)
    }

    /// Creates one child directory exclusively and returns its retained descriptor.
    ///
    /// The inode is prepared under a random staging name and moved atomically,
    /// without replacement, to the requested name.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the destination exists or creation is unsafe.
    pub fn create_child_exclusive(&self, name: impl AsRef<OsStr>, mode: u32) -> FsResult<Self> {
        validate_mode(mode)?;
        let name = validate_component(name.as_ref())?;
        let path = self.path.join(name);
        for _ in 0..STAGING_NAME_ATTEMPTS {
            let staging = random_staging_name(".pohunek-dir-")?;
            let staging_path = self.path.join(&staging);
            match fs::mkdirat(&self.file, &staging, mode_from_raw(mode)) {
                Ok(()) => {}
                Err(rustix::io::Errno::EXIST) => continue,
                Err(source) => {
                    return Err(io_error(
                        "create trusted directory staging",
                        &staging_path,
                        source,
                    ));
                }
            }
            prepare_random_staging_directory_mode(&self.file, &staging, &staging_path, mode)?;
            let child = Self {
                path: path.clone(),
                file: File::from(open_directory_at(&self.file, &staging).map_err(|source| {
                    io_error("open created trusted directory", &staging_path, source)
                })?),
            };
            fs::fchmod(&child.file, mode_from_raw(mode))
                .map_err(|source| io_error("set trusted directory mode", &staging_path, source))?;
            let identity =
                validate_fd(&child.file, &staging_path, EntryKind::Directory, Some(mode))?;
            child
                .sync()
                .map_err(|error| committed_error("create directory", &staging_path, error))?;
            match self.move_no_replace(&staging, self, name)? {
                MoveOutcome::Moved => {
                    if inspect_entry(&self.file, &path, name, EntryKind::Directory, Some(mode))?
                        != Some(identity)
                    {
                        return Err(FsError::IdentityChanged { path });
                    }
                    return Ok(child);
                }
                MoveOutcome::DestinationExists => {
                    let generation = require_entry_generation(
                        &self.file,
                        &staging_path,
                        &staging,
                        EntryKind::Directory,
                        Some(mode),
                        identity,
                    )?;
                    let residue = StagedEntry {
                        directory: self.try_clone_descriptor()?,
                        directory_path: self.path.clone(),
                        name: staging,
                        identity,
                        generation,
                        entry_directory: None,
                    };
                    let _ = residue.remove()?;
                    return Err(FsError::Io {
                        operation: "create trusted directory exclusively",
                        path,
                        source: io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "trusted directory destination already exists",
                        ),
                    });
                }
            }
        }
        Err(FsError::Io {
            operation: "allocate trusted directory staging name",
            path,
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "trusted directory staging collision budget exhausted",
            ),
        })
    }

    /// Acquires a nonblocking exclusive advisory lock retained by descriptors.
    ///
    /// The directory lock makes cooperating users of this API immune to lock-marker
    /// replacement. The marker is also opened without following symlinks and locked.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::LockContended`] when another holder owns the lock.
    pub fn acquire_lock(&self, name: impl AsRef<OsStr>, mode: u32) -> FsResult<AdvisoryLock> {
        validate_mode(mode)?;
        let name = validate_component(name.as_ref())?;
        let path = self.path.join(name);
        // `dup` would share one open-file description with `self.file`, causing
        // the lock to outlive `AdvisoryLock`. Reopen `.` for an independent
        // description whose final close reliably releases the directory lock.
        let directory = File::from(
            open_directory_at(&self.file, OsStr::new("."))
                .map_err(|source| io_error("reopen lock directory", &path, source))?,
        );
        let authority = fs::fstat(&self.file)
            .map_err(|source| io_error("inspect lock authority", &path, source))?;
        let reopened = fs::fstat(&directory)
            .map_err(|source| io_error("inspect reopened lock authority", &path, source))?;
        if authority.st_dev != reopened.st_dev || authority.st_ino != reopened.st_ino {
            return Err(FsError::Io {
                operation: "reopen the same lock directory inode",
                path,
                source: io::Error::other("directory identity changed while reopening"),
            });
        }
        lock_nonblocking(&directory, &path)?;
        let directory = HeldFlock(directory);

        let (fd, created) = match fs::openat(
            &self.file,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            mode_from_raw(mode),
        ) {
            Ok(fd) => (fd, true),
            Err(rustix::io::Errno::EXIST) => (
                fs::openat(
                    &self.file,
                    name,
                    OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|source| io_error("open lock marker", &path, source))?,
                false,
            ),
            Err(source) => return Err(io_error("create lock marker", &path, source)),
        };
        let marker = File::from(fd);
        if created {
            fs::fchmod(&marker, mode_from_raw(mode))
                .map_err(|source| io_error("set lock marker mode", &path, source))?;
        }
        lock_nonblocking(&marker, &path)?;
        let marker = HeldFlock(marker);
        validate_fd(&marker.0, &path, EntryKind::RegularFile, Some(mode))?;
        Ok(AdvisoryLock {
            _marker: marker,
            _directory: directory,
        })
    }

    /// Takes a nonblocking [`LockKind`] lock on the lock file `name` alone.
    ///
    /// The file is created with exactly `mode` when missing and opened
    /// without following symlinks. After the lock is taken the name must
    /// still refer to the locked inode, so a lock file replaced meanwhile is
    /// never mistaken for the one others lock.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::LockContended`] when a conflicting lock is held,
    /// [`FsError::IdentityChanged`] when the name was replaced, and another
    /// [`FsError`] when the file is unsafe.
    pub fn lock_file(
        &self,
        name: impl AsRef<OsStr>,
        mode: u32,
        kind: LockKind,
    ) -> FsResult<FileLock> {
        validate_mode(mode)?;
        let name = validate_component(name.as_ref())?;
        let path = self.path.join(name);
        let (fd, created) = match fs::openat(
            &self.file,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            mode_from_raw(mode),
        ) {
            Ok(fd) => (fd, true),
            Err(rustix::io::Errno::EXIST) => (
                fs::openat(
                    &self.file,
                    name,
                    OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|source| io_error("open lock file", &path, source))?,
                false,
            ),
            Err(source) => return Err(io_error("create lock file", &path, source)),
        };
        let file = File::from(fd);
        if created {
            fs::fchmod(&file, mode_from_raw(mode))
                .map_err(|source| io_error("set lock file mode", &path, source))?;
        }
        let operation = match kind {
            LockKind::Shared => FlockOperation::NonBlockingLockShared,
            LockKind::Exclusive => FlockOperation::NonBlockingLockExclusive,
        };
        match fs::flock(&file, operation) {
            Ok(()) => {}
            Err(source) if source == rustix::io::Errno::AGAIN => {
                return Err(FsError::LockContended { path });
            }
            Err(source) => return Err(io_error("acquire advisory lock", &path, source)),
        }
        let file = HeldFlock(file);
        let identity = validate_fd(&file.0, &path, EntryKind::RegularFile, Some(mode))?;
        if inspect_entry(&self.file, &path, name, EntryKind::RegularFile, Some(mode))?
            != Some(identity)
        {
            return Err(FsError::IdentityChanged { path });
        }
        Ok(FileLock { _file: file })
    }

    /// Takes a nonblocking [`LockKind`] lock on the lock file `name` only if it
    /// already exists, never creating it.
    ///
    /// This is the read-only way to ask whether a holder is active: a missing
    /// file means no holder has ever run here and yields `Ok(None)`. The file is
    /// opened without following symlinks and must still be the locked inode after
    /// the lock is taken. The lock is released when the returned guard drops.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::LockContended`] when a conflicting lock is held,
    /// [`FsError::IdentityChanged`] when the name was replaced, and another
    /// [`FsError`] when the file is unsafe.
    pub fn lock_existing_file(
        &self,
        name: impl AsRef<OsStr>,
        mode: u32,
        kind: LockKind,
    ) -> FsResult<Option<FileLock>> {
        validate_mode(mode)?;
        let name = validate_component(name.as_ref())?;
        let path = self.path.join(name);
        let fd = match fs::openat(
            &self.file,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(source) => return Err(io_error("open lock file", &path, source)),
        };
        let file = File::from(fd);
        let operation = match kind {
            LockKind::Shared => FlockOperation::NonBlockingLockShared,
            LockKind::Exclusive => FlockOperation::NonBlockingLockExclusive,
        };
        match fs::flock(&file, operation) {
            Ok(()) => {}
            Err(source) if source == rustix::io::Errno::AGAIN => {
                return Err(FsError::LockContended { path });
            }
            Err(source) => return Err(io_error("acquire advisory lock", &path, source)),
        }
        let file = HeldFlock(file);
        let identity = validate_fd(&file.0, &path, EntryKind::RegularFile, Some(mode))?;
        if inspect_entry(&self.file, &path, name, EntryKind::RegularFile, Some(mode))?
            != Some(identity)
        {
            return Err(FsError::IdentityChanged { path });
        }
        Ok(Some(FileLock { _file: file }))
    }

    /// Captures a trusted entry's stable device and inode identity.
    ///
    /// A missing name returns `Ok(None)`. Regular files must have exactly one
    /// hard link; directories and sockets must remain linked.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the name or existing entry is unsafe.
    pub fn entry_identity(
        &self,
        name: impl AsRef<OsStr>,
        kind: EntryKind,
    ) -> FsResult<Option<EntryIdentity>> {
        let name = validate_component(name.as_ref())?;
        inspect_entry(&self.file, &self.path.join(name), name, kind, None)
    }

    /// Captures a trusted entry identity after validating its exact mode.
    ///
    /// A missing name returns `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the mode, name, or existing entry is unsafe.
    pub fn entry_identity_with_mode(
        &self,
        name: impl AsRef<OsStr>,
        kind: EntryKind,
        mode: u32,
    ) -> FsResult<Option<EntryIdentity>> {
        validate_mode(mode)?;
        let name = validate_component(name.as_ref())?;
        inspect_entry(&self.file, &self.path.join(name), name, kind, Some(mode))
    }

    /// Lists names from the retained directory descriptor.
    ///
    /// The returned names are untrusted until passed to another descriptor-relative
    /// operation such as [`Self::open_child`] or [`Self::read_file`].
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when descriptor-bound enumeration fails.
    pub fn entry_names(&self) -> FsResult<Vec<OsString>> {
        let entries = fs::Dir::read_from(&self.file)
            .map_err(|source| io_error("open trusted directory enumeration", &self.path, source))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry
                .map_err(|source| io_error("enumerate trusted directory", &self.path, source))?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(OsStr::from_bytes(bytes).to_os_string());
        }
        Ok(names)
    }

    /// Unlinks the entry `name` of this directory without following a link.
    ///
    /// Returns `false` when the name does not exist. A directory is not
    /// removed: `unlinkat` refuses it.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] for an invalid name or an unlink failure other than
    /// absence.
    pub fn remove_entry(&self, name: impl AsRef<OsStr>) -> FsResult<bool> {
        let name = validate_component(name.as_ref())?;
        match fs::unlinkat(&self.file, name, AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(source) => Err(io_error(
                "remove directory entry",
                &self.path.join(name),
                source,
            )),
        }
    }

    /// Removes the child directory `name` only if it is empty.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] for an invalid name or a failure other than absence
    /// or a non-empty directory.
    pub fn remove_empty_child(&self, name: impl AsRef<OsStr>) -> FsResult<EmptyRemoval> {
        let name = validate_component(name.as_ref())?;
        match fs::unlinkat(&self.file, name, AtFlags::REMOVEDIR) {
            Ok(()) => Ok(EmptyRemoval::Removed),
            Err(rustix::io::Errno::NOENT) => Ok(EmptyRemoval::Missing),
            Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) => {
                Ok(EmptyRemoval::NotEmpty)
            }
            Err(source) => Err(io_error(
                "remove empty directory",
                &self.path.join(name),
                source,
            )),
        }
    }

    /// Lists at most `limit` names through the retained descriptor.
    ///
    /// Names are never resolved, so a symbolic link is listed as a name and
    /// never followed. The flag is `true` when more entries exist than `limit`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when descriptor-bound enumeration fails.
    pub fn entry_names_limited(&self, limit: usize) -> FsResult<(Vec<OsString>, bool)> {
        let entries = fs::Dir::read_from(&self.file)
            .map_err(|source| io_error("open trusted directory enumeration", &self.path, source))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry
                .map_err(|source| io_error("enumerate trusted directory", &self.path, source))?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if names.len() == limit {
                return Ok((names, true));
            }
            names.push(OsStr::from_bytes(bytes).to_os_string());
        }
        Ok((names, false))
    }

    /// Binds a Unix listener under a collision-resistant staging name with an
    /// exact mode established before publication.
    ///
    /// The socket is created under a collision-resistant name in this verified
    /// owner-private directory. Its identity is checked around mode setup and
    /// again before the caller can publish it under a stable name.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when randomness, binding, validation, or mode setup
    /// fails, or when the bounded collision budget is exhausted.
    pub fn bind_unix_listener_staged(
        &self,
        prefix: &str,
        mode: u32,
    ) -> FsResult<(OsString, std::os::unix::net::UnixListener, EntryIdentity)> {
        validate_mode(mode)?;
        if prefix.is_empty()
            || !prefix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(FsError::InvalidComponent {
                name: OsString::from(prefix),
            });
        }
        for _ in 0..STAGING_NAME_ATTEMPTS {
            let name = random_staging_name(prefix)?;
            let path = self.path.join(&name);
            match bind_unix_listener_with_mode(&path, mode) {
                Ok(listener) => {
                    let identity = self
                        .entry_identity(&name, EntryKind::Socket)?
                        .ok_or_else(|| FsError::IdentityChanged { path: path.clone() })?;
                    let mode_result = (|| {
                        set_random_staging_mode_at(&self.file, &name, &path, identity, mode)?;
                        if self.entry_identity_with_mode(&name, EntryKind::Socket, mode)?
                            != Some(identity)
                        {
                            return Err(FsError::IdentityChanged { path: path.clone() });
                        }
                        Ok(())
                    })();
                    if let Err(error) = mode_result {
                        drop(listener);
                        if let Ok(StageOutcome::Staged(staged)) =
                            self.stage_random(&name, ".pohunek-socket-stale-", identity)
                        {
                            let _ = staged.remove();
                        }
                        return Err(error);
                    }
                    return Ok((name, listener, identity));
                }
                Err(source) if source.kind() == io::ErrorKind::AddrInUse => {}
                Err(source) => return Err(io_error("bind staged Unix socket", &path, source)),
            }
        }
        Err(FsError::Io {
            operation: "allocate staged Unix socket name",
            path: self.path.clone(),
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "staged Unix socket collision budget exhausted",
            ),
        })
    }

    /// Sets an expected owner-private entry's exact mode without following symlinks.
    ///
    /// The pathname identity is checked before and after the mode change, while
    /// the mutation itself is applied through a retained descriptor. Darwin does
    /// not permit opening pathname sockets for descriptor-bound chmod, so socket
    /// callers use [`Self::bind_unix_listener_staged`] inside a verified private
    /// directory instead.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::IdentityChanged`] if the pathname does not retain
    /// `expected`, or another [`FsError`] when validation or chmod fails.
    pub fn set_entry_mode(
        &self,
        name: impl AsRef<OsStr>,
        expected: EntryIdentity,
        mode: u32,
    ) -> FsResult<()> {
        validate_mode(mode)?;
        let name = validate_component(name.as_ref())?;
        let path = self.path.join(name);
        let before = inspect_entry(&self.file, &path, name, expected.kind, None)?;
        if before != Some(expected) {
            return Err(FsError::IdentityChanged { path });
        }
        set_entry_mode_at(&self.file, name, &path, expected, mode)?;
        let after = inspect_entry(&self.file, &path, name, expected.kind, Some(mode))?;
        if after != Some(expected) {
            return Err(FsError::IdentityChanged { path });
        }
        Ok(())
    }

    /// Opens a trusted regular file for reading through the directory descriptor.
    ///
    /// The name is inspected and opened without following a symbolic link, and
    /// the opened descriptor must be a regular file owned by the effective user,
    /// with exactly `mode`, exactly one hard link, and on macOS no extended ACL
    /// beyond deny entries. The returned descriptor is that validated inode, so
    /// reads through it never observe another file. A missing name returns
    /// `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the mode, name, or entry is unsafe, including a
    /// symbolic link, special file, or file renamed over `name` while it was
    /// being opened, or when the open fails.
    pub fn open_file(&self, name: impl AsRef<OsStr>, mode: u32) -> FsResult<Option<File>> {
        Ok(self
            .open_regular(name.as_ref(), mode, Links::Named)?
            .map(|(file, _path)| file))
    }

    /// Reads an owner-private regular file through the trusted directory descriptor.
    ///
    /// The open is no-follow, the descriptor is validated before reading, and
    /// `max_bytes` bounds memory use even if the file changes during the read.
    ///
    /// The validated descriptor decides what is read. The name is inspected
    /// first only so a symlink or special file is never opened. A writer that
    /// atomically renames a new file over `name` during the read therefore
    /// yields either the old or the new version, each whole, never an error.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the entry is unsafe, too large, or cannot be read.
    pub fn read_file(
        &self,
        name: impl AsRef<OsStr>,
        mode: u32,
        max_bytes: usize,
    ) -> FsResult<Vec<u8>> {
        let name = name.as_ref();
        // A rename over `name` can unlink the inode after it is looked up or
        // opened, and the descriptor then still holds that whole version, so
        // a link count of zero is not a failure here.
        let Some((mut file, path)) = self.open_regular(name, mode, Links::MayBeUnlinked)? else {
            return Err(FsError::Io {
                operation: "inspect trusted file before opening",
                path: self.path.join(name),
                source: io::Error::new(io::ErrorKind::NotFound, "trusted file does not exist"),
            });
        };
        let limit = u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mut bytes = Vec::new();
        std::io::Read::by_ref(&mut file)
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(|source| io_error("read trusted file", &path, source))?;
        if bytes.len() > max_bytes {
            return Err(FsError::FileTooLarge { path, max_bytes });
        }
        Ok(bytes)
    }

    /// Creates, writes, and durably synchronizes one regular file exclusively.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the name exists or the file cannot be created,
    /// validated, written, or synchronized.
    pub fn create_file(
        &self,
        name: impl AsRef<OsStr>,
        contents: &[u8],
        mode: u32,
    ) -> FsResult<EntryIdentity> {
        validate_mode(mode)?;
        let name = validate_component(name.as_ref())?;
        let path = self.path.join(name);
        let fd = fs::openat(
            &self.file,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            mode_from_raw(mode),
        )
        .map_err(|source| io_error("create trusted file exclusively", &path, source))?;
        let mut file = File::from(fd);
        let mut committed = false;
        let result = (|| {
            fs::fchmod(&file, mode_from_raw(mode))
                .map_err(|source| io_error("set trusted file mode", &path, source))?;
            let identity = validate_fd(&file, &path, EntryKind::RegularFile, Some(mode))?;
            file.write_all(contents)
                .map_err(|source| io_error("write trusted file", &path, source))?;
            sync_file(&file)?;
            if inspect_entry(&self.file, &path, name, EntryKind::RegularFile, Some(mode))?
                != Some(identity)
            {
                return Err(FsError::IdentityChanged { path: path.clone() });
            }
            committed = true;
            self.sync()
                .map_err(|error| committed_error("create file", &path, error))?;
            Ok(identity)
        })();
        if result.is_err() && !committed {
            if let Ok(identity) = validate_fd(&file, &path, EntryKind::RegularFile, Some(mode)) {
                if let Ok(StageOutcome::Staged(entry)) =
                    self.stage_random(name, ".pohunek-file-stale-", identity)
                {
                    let _ = entry.remove();
                }
            }
        }
        result
    }

    /// Atomically replaces one owner-private regular file.
    ///
    /// The temporary name is created exclusively, written and durably synchronized,
    /// then renamed over the destination. A post-rename directory-sync failure is
    /// reported separately because the new contents are already authoritative.
    ///
    /// # Errors
    ///
    /// Returns [`AtomicReplaceError::BeforeCommit`] before rename, or
    /// [`AtomicReplaceError::CommittedDurabilityUncertain`] after rename.
    pub fn replace_file(
        &self,
        destination: impl AsRef<OsStr>,
        temporary: impl AsRef<OsStr>,
        contents: &[u8],
        mode: u32,
    ) -> Result<(), AtomicReplaceError> {
        self.replace_file_checked(destination, temporary, contents, mode, || Ok(()))
    }

    /// Atomically replaces one owner-private regular file after a last check.
    ///
    /// Behaves as [`Self::replace_file`], and runs `precommit` once the
    /// temporary file is written and synchronized, immediately before the
    /// destination is revalidated and the rename activates the replacement. An
    /// error from `precommit` is a [`AtomicReplaceError::BeforeCommit`]: the
    /// destination is untouched and the temporary file is removed. The
    /// destination name resolves to either the old or the new complete file at
    /// every instant; there is no interval in which it is missing.
    ///
    /// # Errors
    ///
    /// Returns [`AtomicReplaceError::BeforeCommit`] before rename, or
    /// [`AtomicReplaceError::CommittedDurabilityUncertain`] after rename.
    #[expect(
        clippy::too_many_lines,
        reason = "the write, identity revalidation, commit boundary, and inode-safe cleanup form one auditable transaction"
    )]
    pub fn replace_file_checked(
        &self,
        destination: impl AsRef<OsStr>,
        temporary: impl AsRef<OsStr>,
        contents: &[u8],
        mode: u32,
        precommit: impl FnOnce() -> FsResult<()>,
    ) -> Result<(), AtomicReplaceError> {
        validate_mode(mode).map_err(AtomicReplaceError::BeforeCommit)?;
        let destination =
            validate_component(destination.as_ref()).map_err(AtomicReplaceError::BeforeCommit)?;
        let temporary =
            validate_component(temporary.as_ref()).map_err(AtomicReplaceError::BeforeCommit)?;
        if destination == temporary {
            return Err(AtomicReplaceError::BeforeCommit(
                FsError::InvalidComponent {
                    name: temporary.to_os_string(),
                },
            ));
        }
        let destination_path = self.path.join(destination);
        let temporary_path = self.path.join(temporary);
        let destination_identity = inspect_entry(
            &self.file,
            &destination_path,
            destination,
            EntryKind::RegularFile,
            None,
        )
        .map_err(AtomicReplaceError::BeforeCommit)?;

        let fd = fs::openat(
            &self.file,
            temporary,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            mode_from_raw(mode),
        )
        .map_err(|source| {
            AtomicReplaceError::BeforeCommit(io_error(
                "create atomic replacement temporary file",
                &temporary_path,
                source,
            ))
        })?;
        let mut temporary_file = File::from(fd);
        let prepared = (|| {
            fs::fchmod(&temporary_file, mode_from_raw(mode)).map_err(|source| {
                io_error("set atomic replacement mode", &temporary_path, source)
            })?;
            let temporary_identity = validate_fd(
                &temporary_file,
                &temporary_path,
                EntryKind::RegularFile,
                Some(mode),
            )?;
            temporary_file
                .write_all(contents)
                .map_err(|source| io_error("write atomic replacement", &temporary_path, source))?;
            sync_file(&temporary_file)?;
            if inspect_entry(
                &self.file,
                &temporary_path,
                temporary,
                EntryKind::RegularFile,
                Some(mode),
            )? != Some(temporary_identity)
            {
                return Err(FsError::IdentityChanged {
                    path: temporary_path.clone(),
                });
            }
            Ok(temporary_identity)
        })();
        let temporary_identity = match prepared {
            Ok(identity) => identity,
            Err(error) => {
                if let Ok(identity) = validate_fd(
                    &temporary_file,
                    &temporary_path,
                    EntryKind::RegularFile,
                    Some(mode),
                ) {
                    if let Ok(StageOutcome::Staged(entry)) =
                        self.stage_random(temporary, ".pohunek-replace-stale-", identity)
                    {
                        let _ = entry.remove();
                    }
                }
                return Err(AtomicReplaceError::BeforeCommit(error));
            }
        };
        let activation = if let Err(error) = precommit() {
            Err(error)
        } else if let Some(expected) = destination_identity {
            match inspect_entry(
                &self.file,
                &destination_path,
                destination,
                EntryKind::RegularFile,
                None,
            ) {
                Ok(Some(actual)) if actual == expected => {
                    fs::renameat(&self.file, temporary, &self.file, destination).map_err(|source| {
                        io_error("atomically replace file", &destination_path, source)
                    })
                }
                Ok(_) => Err(FsError::IdentityChanged {
                    path: destination_path.clone(),
                }),
                Err(error) => Err(error),
            }
        } else {
            match fs::renameat_with(
                &self.file,
                temporary,
                &self.file,
                destination,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => Ok(()),
                Err(rustix::io::Errno::EXIST) => Err(FsError::IdentityChanged {
                    path: destination_path.clone(),
                }),
                Err(source)
                    if matches!(
                        source,
                        rustix::io::Errno::NOSYS
                            | rustix::io::Errno::NOTSUP
                            | rustix::io::Errno::INVAL
                    ) =>
                {
                    Err(FsError::AtomicMoveUnsupported {
                        path: destination_path.clone(),
                        source: source.into(),
                    })
                }
                Err(source) => Err(io_error(
                    "atomically install file without replacement",
                    &destination_path,
                    source,
                )),
            }
        };
        if let Err(error) = activation {
            if let Ok(StageOutcome::Staged(entry)) =
                self.stage_random(temporary, ".pohunek-replace-stale-", temporary_identity)
            {
                let _ = entry.remove();
            }
            return Err(AtomicReplaceError::BeforeCommit(error));
        }
        if inspect_entry(
            &self.file,
            &destination_path,
            destination,
            EntryKind::RegularFile,
            Some(mode),
        )
        .map_err(|error| {
            AtomicReplaceError::CommittedDurabilityUncertain(committed_error(
                "validate replaced file",
                &destination_path,
                error,
            ))
        })? != Some(temporary_identity)
        {
            return Err(AtomicReplaceError::CommittedDurabilityUncertain(
                FsError::CommittedDurabilityUncertain {
                    operation: "validate replaced file",
                    path: destination_path,
                    source: io::Error::other(
                        "replacement destination changed after the atomic rename",
                    ),
                },
            ));
        }
        self.sync().map_err(|error| {
            AtomicReplaceError::CommittedDurabilityUncertain(committed_error(
                "replace file",
                &destination_path,
                error,
            ))
        })
    }

    /// Replaces one owner-private regular file by displacing the original.
    ///
    /// The destination is moved aside atomically into a private quarantine
    /// name bound to its inode, its identity, mode, and complete content are
    /// verified on that very inode when `expectation` demands it, and the new
    /// file is then activated with a no-replace rename. A foreign change made
    /// at any earlier moment is therefore seen on the moved inode, and a
    /// foreign file created in the short gap makes the activation fail instead
    /// of being overwritten. On any mismatch the original is moved back
    /// without replacing anything. The temporary file and the directory are
    /// durably synchronized as in [`Self::replace_file`].
    ///
    /// On success the displaced original, if there was one, is returned still
    /// quarantined; the caller decides when to remove it (after the whole
    /// operation is durable) or to restore it with [`StagedEntry::restore`].
    ///
    /// # Errors
    ///
    /// [`DisplacingReplaceError::BeforeCommit`] leaves the destination
    /// unchanged (a mismatch is [`FsError::IdentityChanged`]);
    /// [`DisplacingReplaceError::RecoveryRequired`] names where the original
    /// remains when it could not be moved back.
    pub fn replace_file_displacing(
        &self,
        destination: impl AsRef<OsStr>,
        temporary: impl AsRef<OsStr>,
        contents: &[u8],
        mode: u32,
        expectation: DestinationExpectation<'_>,
    ) -> Result<ReplacedFile, DisplacingReplaceError> {
        validate_mode(mode).map_err(DisplacingReplaceError::BeforeCommit)?;
        let destination = validate_component(destination.as_ref())
            .map_err(DisplacingReplaceError::BeforeCommit)?;
        let temporary =
            validate_component(temporary.as_ref()).map_err(DisplacingReplaceError::BeforeCommit)?;
        if destination == temporary {
            return Err(DisplacingReplaceError::BeforeCommit(
                FsError::InvalidComponent {
                    name: temporary.to_os_string(),
                },
            ));
        }
        let destination_path = self.path.join(destination);
        let temporary_path = self.path.join(temporary);
        let temporary_identity = self
            .write_replacement(temporary, &temporary_path, contents, mode)
            .map_err(DisplacingReplaceError::BeforeCommit)?;
        let displaced = match self.displace_destination(destination, &destination_path, expectation)
        {
            Ok(displaced) => displaced,
            Err(error) => {
                self.discard_temporary(temporary, temporary_identity);
                return Err(error);
            }
        };
        #[cfg(test)]
        run_displace_hook("gap");
        let activation = fs::renameat_with(
            &self.file,
            temporary,
            &self.file,
            destination,
            RenameFlags::NOREPLACE,
        );
        if let Err(source) = activation {
            self.discard_temporary(temporary, temporary_identity);
            let cause = match source {
                rustix::io::Errno::EXIST => FsError::IdentityChanged {
                    path: destination_path,
                },
                rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP | rustix::io::Errno::INVAL => {
                    FsError::AtomicMoveUnsupported {
                        path: destination_path,
                        source: source.into(),
                    }
                }
                other => io_error(
                    "activate replacement without overwriting",
                    &destination_path,
                    other,
                ),
            };
            return Err(restore_displaced_after(displaced, destination, cause));
        }
        #[cfg(test)]
        run_displace_hook("activated");
        let placed = inspect_entry(
            &self.file,
            &destination_path,
            destination,
            EntryKind::RegularFile,
            Some(mode),
        );
        if placed.as_ref().ok().and_then(Option::as_ref) != Some(&temporary_identity) {
            return Err(DisplacingReplaceError::CommittedDurabilityUncertain {
                source: FsError::CommittedDurabilityUncertain {
                    operation: "validate replaced file",
                    path: destination_path,
                    source: io::Error::other(
                        "replacement destination changed after the atomic rename",
                    ),
                },
                displaced: displaced.map(Box::new),
                written: temporary_identity,
            });
        }
        match self.sync() {
            Ok(()) => Ok(ReplacedFile {
                displaced,
                written: temporary_identity,
            }),
            Err(error) => Err(DisplacingReplaceError::CommittedDurabilityUncertain {
                source: committed_error("replace file", &destination_path, error),
                displaced: displaced.map(Box::new),
                written: temporary_identity,
            }),
        }
    }

    /// Creates, fills, and durably synchronizes the replacement file.
    fn write_replacement(
        &self,
        temporary: &OsStr,
        temporary_path: &Path,
        contents: &[u8],
        mode: u32,
    ) -> FsResult<EntryIdentity> {
        let fd = fs::openat(
            &self.file,
            temporary,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            mode_from_raw(mode),
        )
        .map_err(|source| {
            io_error(
                "create atomic replacement temporary file",
                temporary_path,
                source,
            )
        })?;
        let mut file = File::from(fd);
        let prepared = (|| {
            fs::fchmod(&file, mode_from_raw(mode)).map_err(|source| {
                io_error("set atomic replacement mode", temporary_path, source)
            })?;
            let identity = validate_fd(&file, temporary_path, EntryKind::RegularFile, Some(mode))?;
            file.write_all(contents)
                .map_err(|source| io_error("write atomic replacement", temporary_path, source))?;
            sync_file(&file)?;
            if inspect_entry(
                &self.file,
                temporary_path,
                temporary,
                EntryKind::RegularFile,
                Some(mode),
            )? != Some(identity)
            {
                return Err(FsError::IdentityChanged {
                    path: temporary_path.to_path_buf(),
                });
            }
            Ok(identity)
        })();
        if prepared.is_err() {
            if let Ok(identity) =
                validate_fd(&file, temporary_path, EntryKind::RegularFile, Some(mode))
            {
                self.discard_temporary(temporary, identity);
            }
        }
        prepared
    }

    /// Removes an unactivated replacement file if it is still the same inode.
    fn discard_temporary(&self, temporary: &OsStr, identity: EntryIdentity) {
        if let Ok(StageOutcome::Staged(entry)) =
            self.stage_random(temporary, ".pohunek-replace-stale-", identity)
        {
            let _ = entry.remove();
        }
    }

    /// Moves the destination aside as `expectation` requires and verifies it.
    fn displace_destination(
        &self,
        destination: &OsStr,
        destination_path: &Path,
        expectation: DestinationExpectation<'_>,
    ) -> Result<Option<StagedEntry>, DisplacingReplaceError> {
        let changed = || {
            DisplacingReplaceError::BeforeCommit(FsError::IdentityChanged {
                path: destination_path.to_path_buf(),
            })
        };
        let before = |error| DisplacingReplaceError::BeforeCommit(error);
        let identity = match expectation {
            DestinationExpectation::Absent => return Ok(None),
            DestinationExpectation::Any => {
                match inspect_entry(
                    &self.file,
                    destination_path,
                    destination,
                    EntryKind::RegularFile,
                    None,
                )
                .map_err(before)?
                {
                    Some(identity) => identity,
                    None => return Ok(None),
                }
            }
            DestinationExpectation::Exact { identity, .. } => identity,
        };
        let staged = match self
            .stage_random(destination, DISPLACED_ORIGINAL_PREFIX, identity)
            .map_err(before)?
        {
            StageOutcome::Staged(staged) => staged,
            StageOutcome::Missing if matches!(expectation, DestinationExpectation::Any) => {
                return Ok(None);
            }
            _ => return Err(changed()),
        };
        if let DestinationExpectation::Exact { mode, content, .. } = expectation {
            let matches_decision = staged.path().file_name().is_some_and(|name| {
                self.read_file(name, mode, content.len())
                    .is_ok_and(|actual| actual == content)
            });
            if !matches_decision {
                return Err(match staged.restore(destination) {
                    Ok(MoveOutcome::Moved) => changed(),
                    Ok(_) => DisplacingReplaceError::RecoveryRequired {
                        quarantine: staged.path(),
                        source: FsError::RecoveryConflict {
                            path: destination_path.to_path_buf(),
                        },
                    },
                    Err(error) => DisplacingReplaceError::RecoveryRequired {
                        quarantine: error
                            .recovery_path()
                            .map_or_else(|| staged.path(), Path::to_path_buf),
                        source: error,
                    },
                });
            }
        }
        Ok(Some(staged))
    }

    /// Atomically moves one entry without replacing an existing destination,
    /// then synchronizes both directories.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] for invalid names, unsupported kernel primitives, or I/O.
    pub fn move_no_replace(
        &self,
        source: impl AsRef<OsStr>,
        destination_dir: &TrustedDir,
        destination: impl AsRef<OsStr>,
    ) -> FsResult<MoveOutcome> {
        let source = validate_component(source.as_ref())?;
        let destination = validate_component(destination.as_ref())?;
        let destination_path = destination_dir.path.join(destination);
        match self.move_no_replace_unsynced(source, destination_dir, destination)? {
            MoveOutcome::Moved => {}
            other => return Ok(other),
        }
        self.sync()
            .map_err(|error| committed_error("move entry", &self.path.join(source), error))?;
        destination_dir
            .sync()
            .map_err(|error| committed_error("move entry", &destination_path, error))?;
        Ok(MoveOutcome::Moved)
    }

    /// [`Self::move_no_replace`] without synchronizing either directory.
    ///
    /// For a move whose loss in a crash only repeats work, such as renaming a
    /// directory to a tombstone that the next start finishes deleting.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] for invalid names, unsupported kernel primitives, or I/O.
    pub fn move_no_replace_unsynced(
        &self,
        source: impl AsRef<OsStr>,
        destination_dir: &TrustedDir,
        destination: impl AsRef<OsStr>,
    ) -> FsResult<MoveOutcome> {
        let source = validate_component(source.as_ref())?;
        let destination = validate_component(destination.as_ref())?;
        let destination_path = destination_dir.path.join(destination);
        if let Some(source) = injected_move_failure() {
            return Err(io_error(
                "move entry without replacement",
                &destination_path,
                source,
            ));
        }
        match fs::renameat_with(
            &self.file,
            source,
            &destination_dir.file,
            destination,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => return Ok(MoveOutcome::DestinationExists),
            Err(source)
                if matches!(
                    source,
                    rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP | rustix::io::Errno::INVAL
                ) =>
            {
                return Err(FsError::AtomicMoveUnsupported {
                    path: destination_path,
                    source: source.into(),
                });
            }
            Err(source) => {
                return Err(io_error(
                    "move entry without replacement",
                    &destination_path,
                    source,
                ));
            }
        }
        Ok(MoveOutcome::Moved)
    }

    /// Moves an expected inode to a staging name without replacement.
    ///
    /// A raced identity is restored to the source name before
    /// [`StageOutcome::IdentityChanged`] is returned.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when inspection, movement, or recovery fails.
    #[expect(
        clippy::too_many_lines,
        reason = "staging keeps the namespace commit boundary and every recovery path contiguous"
    )]
    pub fn stage(
        &self,
        source: impl AsRef<OsStr>,
        staging: impl AsRef<OsStr>,
        expected: EntryIdentity,
    ) -> FsResult<StageOutcome> {
        let source = validate_component(source.as_ref())?;
        let staging = validate_component(staging.as_ref())?;
        let Some(current) = inspect_entry_generation(
            &self.file,
            &self.path.join(source),
            source,
            expected.kind,
            None,
        )?
        else {
            return Ok(StageOutcome::Missing);
        };
        if current.identity != expected {
            return Ok(StageOutcome::IdentityChanged);
        }
        let directory = self.file.try_clone().map_err(|source_error| {
            io_error(
                "duplicate staging directory descriptor",
                &self.path,
                source_error,
            )
        })?;
        let staged_path = self.path.join(staging);
        match self.move_no_replace(source, self, staging) {
            Ok(MoveOutcome::Moved) => {}
            Ok(MoveOutcome::DestinationExists) => return Ok(StageOutcome::DestinationExists),
            Err(error @ FsError::CommittedDurabilityUncertain { .. }) => {
                let staged = StagedEntry {
                    directory,
                    directory_path: self.path.clone(),
                    name: staging.to_os_string(),
                    identity: expected,
                    generation: current,
                    entry_directory: None,
                };
                return Err(recover_staging_failure(&staged, source, error));
            }
            Err(error) => return Err(error),
        }
        let staged = match inspect_entry_generation(
            &self.file,
            &staged_path,
            staging,
            expected.kind,
            None,
        ) {
            Ok(staged) => staged,
            Err(error) => {
                let staged = StagedEntry {
                    directory,
                    directory_path: self.path.clone(),
                    name: staging.to_os_string(),
                    identity: expected,
                    generation: current,
                    entry_directory: None,
                };
                return Err(recover_staging_failure(&staged, source, error));
            }
        };
        if staged.map(|generation| generation.identity) != Some(expected) {
            match self.move_no_replace(staging, self, source)? {
                MoveOutcome::Moved => return Ok(StageOutcome::IdentityChanged),
                MoveOutcome::DestinationExists => {
                    return Err(FsError::RecoveryConflict {
                        path: self.path.join(source),
                    });
                }
            }
        }
        let entry_directory = if expected.kind == EntryKind::Directory {
            let descriptor = open_directory_at(&self.file, staging)
                .map(File::from)
                .map_err(|source| io_error("open staged directory", &staged_path, source));
            let descriptor = match descriptor {
                Ok(descriptor) => descriptor,
                Err(error) => {
                    let staged = StagedEntry {
                        directory,
                        directory_path: self.path.clone(),
                        name: staging.to_os_string(),
                        identity: expected,
                        generation: staged.expect("validated staged generation exists"),
                        entry_directory: None,
                    };
                    return Err(recover_staging_failure(&staged, source, error));
                }
            };
            let validated = validate_fd_base(&descriptor, &staged_path, EntryKind::Directory)
                .and_then(|identity| {
                    if identity != expected {
                        return Err(FsError::IdentityChanged {
                            path: staged_path.clone(),
                        });
                    }
                    inspect_entry(&self.file, &staged_path, staging, expected.kind, None).and_then(
                        |current| {
                            if current == Some(expected) {
                                Ok(())
                            } else {
                                Err(FsError::IdentityChanged {
                                    path: staged_path.clone(),
                                })
                            }
                        },
                    )
                });
            if let Err(error) = validated {
                let staged = StagedEntry {
                    directory,
                    directory_path: self.path.clone(),
                    name: staging.to_os_string(),
                    identity: expected,
                    generation: staged.expect("validated staged generation exists"),
                    entry_directory: Some(descriptor),
                };
                return Err(recover_staging_failure(&staged, source, error));
            }
            Some(descriptor)
        } else {
            None
        };
        Ok(StageOutcome::Staged(StagedEntry {
            directory,
            directory_path: self.path.clone(),
            name: staging.to_os_string(),
            identity: expected,
            generation: staged.expect("validated staged generation exists"),
            entry_directory,
        }))
    }

    /// Moves an expected inode to a collision-resistant quarantine name.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when staging fails or the bounded collision budget
    /// is exhausted.
    pub fn stage_random(
        &self,
        source: impl AsRef<OsStr>,
        prefix: &str,
        expected: EntryIdentity,
    ) -> FsResult<StageOutcome> {
        for _ in 0..STAGING_NAME_ATTEMPTS {
            let staging = random_staging_name(prefix)?;
            match self.stage(source.as_ref(), staging, expected)? {
                StageOutcome::DestinationExists => {}
                outcome => return Ok(outcome),
            }
        }
        Err(FsError::Io {
            operation: "allocate staging quarantine name",
            path: self.path.join(source.as_ref()),
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "staging quarantine collision budget exhausted",
            ),
        })
    }

    /// Durably synchronizes this directory descriptor.
    ///
    /// On Apple platforms this uses `F_FULLFSYNC`; other Unix platforms use `fsync`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the operating system cannot complete synchronization.
    pub fn sync(&self) -> FsResult<()> {
        durable_sync(&self.file)
            .map_err(|source| io_error("durably synchronize directory", &self.path, source))
    }

    /// Opens and validates a regular file below this directory for reading.
    ///
    /// The name is inspected first only so a symbolic link or special file is
    /// never opened; the descriptor validated after the open decides what the
    /// caller reads. A missing name is `None`. `links` states whether an inode
    /// that lost its name to a rename after the lookup is still acceptable; a
    /// hard-linked file is refused either way.
    fn open_regular(
        &self,
        name: &OsStr,
        mode: u32,
        links: Links,
    ) -> FsResult<Option<(File, PathBuf)>> {
        validate_mode(mode)?;
        let name = validate_component(name)?;
        let path = self.path.join(name);
        if inspect_entry_links(
            &self.file,
            &path,
            name,
            EntryKind::RegularFile,
            Some(mode),
            links,
        )?
        .is_none()
        {
            return Ok(None);
        }
        run_read_interleave(ReadStage::BeforeOpen);
        // `NONBLOCK` keeps a FIFO renamed over `name` after the inspection
        // from blocking the open before validation rejects it.
        let fd = fs::openat(
            &self.file,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|source| io_error("open trusted file", &path, source))?;
        let file = File::from(fd);
        run_read_interleave(ReadStage::BeforeValidate);
        validate_fd_links(&file, &path, EntryKind::RegularFile, Some(mode), links)?;
        Ok(Some((file, path)))
    }

    fn open_absolute_inner(path: &Path, mode: u32, create: bool) -> FsResult<Self> {
        validate_mode(mode)?;
        let components = absolute_components(path)?;
        let root_fd = fs::open(
            Path::new("/"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|source| io_error("open filesystem root", Path::new("/"), source))?;
        let mut directory = Self {
            path: PathBuf::from("/"),
            file: File::from(root_fd),
        };
        let root_stat = fs::fstat(&directory.file)
            .map_err(|source| io_error("inspect filesystem root", Path::new("/"), source))?;
        let system_uid = stat_uid(&root_stat);
        let effective_uid = rustix::process::geteuid().as_raw();
        if components.is_empty() {
            validate_fd(&directory.file, path, EntryKind::Directory, Some(mode))?;
            return Ok(directory);
        }
        let final_index = components.len() - 1;
        for (index, component) in components.into_iter().enumerate() {
            let enforce_policy = index == final_index;
            directory = directory.open_child_inner(component, mode, create, enforce_policy)?;
            if index != final_index {
                validate_ancestor(
                    &directory.file,
                    &directory.path,
                    mode,
                    effective_uid,
                    system_uid,
                    None,
                )?;
            }
        }
        Ok(directory)
    }

    fn open_child_inner(
        &self,
        name: &OsStr,
        mode: u32,
        create: bool,
        enforce_policy: bool,
    ) -> FsResult<Self> {
        validate_mode(mode)?;
        let name = validate_component(name)?;
        let path = self.path.join(name);
        match open_directory_at(&self.file, name) {
            Ok(fd) => {
                let child = Self {
                    path: path.clone(),
                    file: File::from(fd),
                };
                validate_fd_base(&child.file, &path, EntryKind::Directory)?;
                if enforce_policy {
                    validate_fd(&child.file, &path, EntryKind::Directory, Some(mode))?;
                }
                return Ok(child);
            }
            Err(rustix::io::Errno::NOENT) if create => {}
            Err(source) => return Err(io_error("open trusted directory", &path, source)),
        }

        for _ in 0..STAGING_NAME_ATTEMPTS {
            let staging = random_staging_name(".pohunek-dir-")?;
            let staging_path = self.path.join(&staging);
            match fs::mkdirat(&self.file, &staging, mode_from_raw(mode)) {
                Ok(()) => {}
                Err(rustix::io::Errno::EXIST) => continue,
                Err(source) => {
                    return Err(io_error(
                        "create trusted directory staging",
                        &staging_path,
                        source,
                    ));
                }
            }
            prepare_random_staging_directory_mode(&self.file, &staging, &staging_path, mode)?;
            let child = Self {
                path: path.clone(),
                file: File::from(open_directory_at(&self.file, &staging).map_err(|source| {
                    io_error("open created trusted directory", &staging_path, source)
                })?),
            };
            validate_fd_owner(&child.file, &staging_path)?;
            fs::fchmod(&child.file, mode_from_raw(mode))
                .map_err(|source| io_error("set trusted directory mode", &staging_path, source))?;
            let identity =
                validate_fd(&child.file, &staging_path, EntryKind::Directory, Some(mode))?;
            child
                .sync()
                .map_err(|error| committed_error("create directory", &staging_path, error))?;
            match self.move_no_replace(&staging, self, name)? {
                MoveOutcome::Moved => {
                    if inspect_entry(&self.file, &path, name, EntryKind::Directory, Some(mode))?
                        != Some(identity)
                    {
                        return Err(FsError::IdentityChanged { path });
                    }
                    return Ok(child);
                }
                MoveOutcome::DestinationExists => {
                    let generation = require_entry_generation(
                        &self.file,
                        &staging_path,
                        &staging,
                        EntryKind::Directory,
                        Some(mode),
                        identity,
                    )?;
                    let residue = StagedEntry {
                        directory: self.file.try_clone().map_err(|source| {
                            io_error("duplicate trusted directory descriptor", &self.path, source)
                        })?,
                        directory_path: self.path.clone(),
                        name: staging,
                        identity,
                        generation,
                        entry_directory: None,
                    };
                    let _ = residue.remove()?;
                    let fd = open_directory_at(&self.file, name).map_err(|source| {
                        io_error("open raced trusted directory", &path, source)
                    })?;
                    let existing = Self {
                        path: path.clone(),
                        file: File::from(fd),
                    };
                    validate_fd(&existing.file, &path, EntryKind::Directory, Some(mode))?;
                    return Ok(existing);
                }
            }
        }
        Err(FsError::Io {
            operation: "allocate trusted directory staging name",
            path,
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "trusted directory staging collision budget exhausted",
            ),
        })
    }
}

/// Mask of the permission bits that grant group or other access to a private
/// socket endpoint entry.
const ENDPOINT_GROUP_OTHER_ACCESS_MASK: u32 = 0o077;

/// Checks that an existing runtime directory and daemon socket are private to
/// `effective_uid`, with the full [`TrustedDir`] validation this module
/// implements: no symbolic link on any path component, every ancestor passing
/// the ancestor policy (ownership, writability, ACL), and each existing entry
/// owned by `effective_uid`, of the required kind, granting no access to group
/// or other, and carrying a private ACL.
///
/// This is the one private-endpoint validator; the socket resolver of
/// [`crate::socket_endpoint`] calls it, and no second implementation exists
/// (#2563). An entry that does not exist passes: no daemon is listening yet,
/// and connecting reports that. The socket's own ACL is not queried — a bound
/// socket cannot be opened for an fd-based ACL read without connecting — but
/// its parent directory's ACL is checked, and a socket inherits its parent's
/// ACL on creation.
///
/// # Errors
///
/// Returns [`pohunek_paths::PathError::UnsafeSocketEndpoint`] for the first
/// entry or ancestor that fails.
pub fn verify_private_socket_endpoint(
    runtime_dir: &Path,
    socket: &Path,
    effective_uid: u32,
) -> Result<(), pohunek_paths::PathError> {
    validate_private_endpoint_entry(runtime_dir, EntryKind::Directory, effective_uid)
        .map_err(|error| endpoint_path_error(runtime_dir, &error))?;
    validate_private_endpoint_entry(socket, EntryKind::Socket, effective_uid)
        .map_err(|error| endpoint_path_error(socket, &error))?;
    Ok(())
}

/// Validates one endpoint entry: walks `path` component by component without
/// following symlinks, validates every ancestor with [`validate_ancestor`],
/// and validates the final entry's kind, owner, mode bits and link count.
///
/// A missing final entry passes. A directory final entry is additionally
/// opened and its ACL checked through the descriptor, so the check is bound to
/// the validated inode.
fn validate_private_endpoint_entry(
    path: &Path,
    kind: EntryKind,
    effective_uid: u32,
) -> FsResult<()> {
    let components = absolute_components(path)?;
    let Some(final_index) = components.len().checked_sub(1) else {
        return Err(FsError::InvalidAbsolutePath {
            path: path.to_path_buf(),
        });
    };
    let root_fd = fs::open(
        Path::new("/"),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|source| io_error("open filesystem root", Path::new("/"), source))?;
    let root_file = File::from(root_fd);
    let root_stat = fs::fstat(&root_file)
        .map_err(|source| io_error("inspect filesystem root", Path::new("/"), source))?;
    let system_uid = stat_uid(&root_stat);
    // Ancestors are validated against the process's real effective uid, exactly
    // as `TrustedDir` does; the caller-supplied `effective_uid` applies to the
    // endpoint entries themselves (it is a test seam: tests simulate a foreign
    // owner by passing a different uid, which must not implicate the ancestors
    // the real process owns).
    let process_uid = rustix::process::geteuid().as_raw();
    let mut directory = TrustedDir {
        path: PathBuf::from("/"),
        file: root_file,
    };
    for (index, component) in components.into_iter().enumerate() {
        let name = validate_component(component)?;
        let child_path = directory.path.join(name);
        if index == final_index {
            let stat = match fs::statat(&directory.file, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(rustix::io::Errno::NOENT) => return Ok(()),
                Err(source) => return Err(io_error("inspect trusted entry", &child_path, source)),
            };
            validate_endpoint_stat(&stat, &child_path, kind, effective_uid)?;
            if kind == EntryKind::Directory {
                let fd = open_directory_at(&directory.file, name)
                    .map_err(|source| io_error("open trusted directory", &child_path, source))?;
                let child = TrustedDir {
                    path: child_path.clone(),
                    file: File::from(fd),
                };
                let fd_stat = fs::fstat(&child.file).map_err(|source| {
                    io_error("inspect trusted descriptor", &child_path, source)
                })?;
                validate_endpoint_stat(&fd_stat, &child_path, kind, effective_uid)?;
                validate_private_acl(&child.file, &child_path)?;
            }
            return Ok(());
        }
        // A missing ancestor means the whole endpoint is absent: no daemon is
        // listening yet, and connecting reports that.
        if matches!(
            fs::statat(&directory.file, name, AtFlags::SYMLINK_NOFOLLOW),
            Err(rustix::io::Errno::NOENT)
        ) {
            return Ok(());
        }
        directory = directory.open_child_inner(component, 0o700, false, false)?;
        validate_ancestor(
            &directory.file,
            &directory.path,
            0o700,
            process_uid,
            system_uid,
            None,
        )?;
    }
    Ok(())
}

/// Validates one endpoint entry's stat: kind, owner, group/other access bits
/// and link count, against `expected_uid`.
fn validate_endpoint_stat(
    stat: &Stat,
    path: &Path,
    kind: EntryKind,
    expected_uid: u32,
) -> FsResult<()> {
    let actual_type = FileType::from_raw_mode(stat.st_mode);
    if !kind.matches(actual_type) {
        return Err(FsError::UnsafeType {
            path: path.to_path_buf(),
            expected: kind,
            actual: file_type_name(actual_type),
        });
    }
    let actual_uid = stat_uid(stat);
    if actual_uid != expected_uid {
        return Err(FsError::UnsafeOwner {
            path: path.to_path_buf(),
            actual: actual_uid,
            expected: expected_uid,
        });
    }
    let mode = stat_mode(stat);
    if mode & ENDPOINT_GROUP_OTHER_ACCESS_MASK != 0 {
        return Err(FsError::UnsafeMode {
            path: path.to_path_buf(),
            actual: mode,
            expected: mode & !ENDPOINT_GROUP_OTHER_ACCESS_MASK,
        });
    }
    let links = stat_links(stat);
    if links == 0 {
        return Err(FsError::UnsafeLinkCount {
            path: path.to_path_buf(),
            actual: links,
        });
    }
    Ok(())
}

/// The path an [`FsError`] names, when it names one.
fn fs_error_path(error: &FsError) -> Option<&Path> {
    match error {
        FsError::InvalidComponent { .. } | FsError::InvalidMode { .. } => None,
        FsError::InvalidAbsolutePath { path }
        | FsError::FileTooLarge { path, .. }
        | FsError::UnsafeType { path, .. }
        | FsError::UnsafeOwner { path, .. }
        | FsError::UnsafeMode { path, .. }
        | FsError::UnsafeAcl { path }
        | FsError::UnsafeLinkCount { path, .. }
        | FsError::LockContended { path }
        | FsError::AtomicMoveUnsupported { path, .. }
        | FsError::RecoveryConflict { path }
        | FsError::StagedRecoveryRequired { path, .. }
        | FsError::IdentityChanged { path }
        | FsError::CommittedDurabilityUncertain { path, .. }
        | FsError::Io { path, .. } => Some(path),
    }
}

/// Maps an [`FsError`] of the endpoint walk to the endpoint's typed path error.
///
/// A failure naming a path other than the endpoint entry itself is an ancestor
/// failure and reports [`pohunek_paths::UnsafeEndpointReason::UnsafeAncestor`].
fn endpoint_path_error(path: &Path, error: &FsError) -> pohunek_paths::PathError {
    use pohunek_paths::UnsafeEndpointReason;
    let is_ancestor = fs_error_path(error).is_some_and(|named| named != path);
    let reason = if is_ancestor {
        UnsafeEndpointReason::UnsafeAncestor
    } else {
        match &error {
            FsError::UnsafeType {
                expected, actual, ..
            } => {
                if *actual == file_type_name(FileType::Symlink) {
                    UnsafeEndpointReason::Symlink
                } else {
                    match expected {
                        EntryKind::Directory => UnsafeEndpointReason::NotDirectory,
                        EntryKind::Socket => UnsafeEndpointReason::NotSocket,
                        _ => UnsafeEndpointReason::Unreadable(io::ErrorKind::Other),
                    }
                }
            }
            FsError::UnsafeOwner {
                actual, expected, ..
            } => UnsafeEndpointReason::ForeignOwner {
                owner: *actual,
                expected: *expected,
            },
            FsError::UnsafeMode { actual, .. } => UnsafeEndpointReason::GroupOrOtherAccess {
                mode: actual & MODE_MASK,
            },
            FsError::UnsafeAcl { .. } => UnsafeEndpointReason::UnsafeAcl,
            // Kind and symlink refusals come from the `statat` above as
            // `UnsafeType`; an I/O failure here is an inspection failure.
            FsError::Io { source, .. } => UnsafeEndpointReason::Unreadable(source.kind()),
            _ => UnsafeEndpointReason::Unreadable(io::ErrorKind::Other),
        }
    };
    pohunek_paths::PathError::UnsafeSocketEndpoint {
        path: path.to_path_buf(),
        reason,
    }
}

fn recover_staging_failure(staged: &StagedEntry, source: &OsStr, error: FsError) -> FsError {
    let staged_path = staged.path();
    match staged.restore(source) {
        Ok(MoveOutcome::Moved) => error,
        Ok(MoveOutcome::DestinationExists) => FsError::StagedRecoveryRequired {
            path: staged_path,
            source: Box::new(FsError::RecoveryConflict {
                path: staged.directory_path.join(source),
            }),
        },
        Err(recovery) => {
            let path = match &recovery {
                FsError::CommittedDurabilityUncertain { path, .. }
                | FsError::StagedRecoveryRequired { path, .. } => path.clone(),
                _ => staged_path,
            };
            FsError::StagedRecoveryRequired {
                path,
                source: Box::new(recovery),
            }
        }
    }
}

fn validate_ancestor(
    file: &File,
    path: &Path,
    private_mode: u32,
    effective_uid: u32,
    system_uid: u32,
    admin_group: Option<u32>,
) -> FsResult<()> {
    let stat =
        fs::fstat(file).map_err(|source| io_error("inspect trusted ancestor", path, source))?;
    let mode = stat_mode(&stat);
    let owner = stat_uid(&stat);
    if owner == system_uid && mode & 0o1000 != 0 {
        validate_private_acl(file, path)?;
        return Ok(());
    }
    if owner == effective_uid {
        let group_write_allowed = admin_group == Some(stat_gid(&stat));
        let forbidden = if group_write_allowed { 0o002 } else { 0o022 };
        if mode & forbidden != 0 {
            return Err(FsError::UnsafeMode {
                path: path.to_path_buf(),
                actual: mode,
                expected: private_mode,
            });
        }
        validate_private_acl(file, path)?;
        return Ok(());
    }
    if owner == system_uid && mode & 0o022 == 0 {
        validate_private_acl(file, path)?;
        return Ok(());
    }
    Err(FsError::UnsafeOwner {
        path: path.to_path_buf(),
        actual: owner,
        expected: effective_uid,
    })
}

impl StagedEntry {
    /// Returns the diagnostic path currently naming the staged entry.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.directory_path.join(&self.name)
    }

    /// Returns the identity captured before the entry was staged.
    #[must_use]
    pub fn identity(&self) -> EntryIdentity {
        self.identity
    }

    /// Removes the staged entry only if its filesystem identity and generation
    /// are unchanged.
    ///
    /// The caller must retain the lifecycle, daemon-instance, or worker
    /// authority that serialized the staging operation. Pohunek's owner-only
    /// filesystem boundary treats processes running as the same effective UID
    /// as trusted; the retained parent descriptor prevents ancestor retargeting.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when inspection, removal, or directory sync fails.
    pub fn remove(self) -> FsResult<RemoveOutcome> {
        let original_path = self.directory_path.join(&self.name);
        let current = inspect_entry_generation(
            &self.directory,
            &original_path,
            &self.name,
            self.identity.kind,
            None,
        )?;
        match current {
            None => return Ok(RemoveOutcome::Missing),
            Some(current) if current != self.generation => {
                return Ok(RemoveOutcome::IdentityChanged);
            }
            Some(_) => {}
        }
        let quarantine = move_to_random_quarantine(
            &self.directory,
            &self.directory_path,
            &self.name,
            REMOVE_QUARANTINE_PREFIX,
        )?;
        let Some(quarantine) = quarantine else {
            return Ok(RemoveOutcome::Missing);
        };
        let path = self.directory_path.join(&quarantine);
        if inspect_entry(
            &self.directory,
            &path,
            &quarantine,
            self.identity.kind,
            None,
        )? != Some(self.identity)
        {
            let directory = TrustedDir {
                path: self.directory_path.clone(),
                file: self.directory.try_clone().map_err(|source| {
                    io_error(
                        "duplicate staging directory descriptor",
                        &self.directory_path,
                        source,
                    )
                })?,
            };
            match directory.move_no_replace(&quarantine, &directory, &self.name)? {
                MoveOutcome::Moved => {}
                MoveOutcome::DestinationExists => {
                    return Err(FsError::RecoveryConflict {
                        path: original_path,
                    });
                }
            }
            return Ok(RemoveOutcome::IdentityChanged);
        }
        let flags = if self.identity.kind == EntryKind::Directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        match fs::unlinkat(&self.directory, &quarantine, flags) {
            Ok(()) => {}
            Err(rustix::io::Errno::NOENT) => {
                return Err(FsError::IdentityChanged {
                    path: original_path,
                });
            }
            Err(source) => return Err(io_error("remove staged entry", &path, source)),
        }
        durable_sync(&self.directory).map_err(|source| FsError::CommittedDurabilityUncertain {
            operation: "remove staged entry",
            path: path.clone(),
            source,
        })?;
        Ok(RemoveOutcome::Removed)
    }

    /// Removes a staged directory tree through its retained directory descriptor.
    ///
    /// The caller must retain the transaction or instance authority that made
    /// the staging rename exclusive. Descendants are never followed through
    /// symlinks, and the final parent unlink is attempted only while the staged
    /// name still identifies the retained root inode.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the staged entry is not a directory, its identity
    /// changes, an unsafe descendant is encountered, or synchronization fails.
    pub fn remove_tree(mut self) -> FsResult<RemoveOutcome> {
        let path = self.path();
        if self.identity.kind != EntryKind::Directory {
            return Err(FsError::UnsafeType {
                path,
                expected: EntryKind::Directory,
                actual: file_type_name(match self.identity.kind {
                    EntryKind::RegularFile => FileType::RegularFile,
                    EntryKind::Directory => FileType::Directory,
                    EntryKind::Socket => FileType::Socket,
                    EntryKind::Symlink => FileType::Symlink,
                }),
            });
        }
        let entry = self
            .entry_directory
            .take()
            .ok_or_else(|| FsError::IdentityChanged { path: path.clone() })?;
        if validate_fd_base(&entry, &path, EntryKind::Directory)? != self.identity {
            return Ok(RemoveOutcome::IdentityChanged);
        }
        remove_directory_contents(&entry, &path)?;
        if inspect_entry(
            &self.directory,
            &path,
            &self.name,
            EntryKind::Directory,
            None,
        )? != Some(self.identity)
        {
            return Ok(RemoveOutcome::IdentityChanged);
        }
        match fs::unlinkat(&self.directory, &self.name, AtFlags::REMOVEDIR) {
            Ok(()) => {}
            Err(rustix::io::Errno::NOENT) => return Ok(RemoveOutcome::IdentityChanged),
            Err(source) => return Err(io_error("remove staged directory tree", &path, source)),
        }
        durable_sync(&self.directory).map_err(|source| FsError::CommittedDurabilityUncertain {
            operation: "remove staged directory tree",
            path,
            source,
        })?;
        Ok(RemoveOutcome::Removed)
    }

    /// Restores the staged entry without replacing an occupied destination.
    ///
    /// The entry is parked under a private `.pohunek-restore-*` name while its
    /// identity is verified and then moved to `destination`. Every failure
    /// after the park is returned as [`FsError::StagedRecoveryRequired`] whose
    /// path is where the entry really is at that moment (the parking name, or
    /// the destination when only the final synchronization failed), so callers
    /// never point an operator at a name that no longer exists.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] when the atomic move or synchronization fails.
    pub fn restore(&self, destination: impl AsRef<OsStr>) -> FsResult<MoveOutcome> {
        let destination = validate_component(destination.as_ref())?;
        let directory = TrustedDir {
            path: self.directory_path.clone(),
            file: self.directory.try_clone().map_err(|source| {
                io_error(
                    "duplicate staging directory descriptor",
                    &self.directory_path,
                    source,
                )
            })?,
        };
        let staged_path = self.directory_path.join(&self.name);
        let located = |error: FsError, at: &Path| FsError::StagedRecoveryRequired {
            path: at.to_path_buf(),
            source: Box::new(error),
        };
        let quarantine = match move_to_random_quarantine(
            &self.directory,
            &self.directory_path,
            &self.name,
            RESTORE_PREFIX,
        ) {
            Ok(Some(quarantine)) => quarantine,
            Ok(None) => {
                return Err(FsError::IdentityChanged { path: staged_path });
            }
            // The rename committed; only its synchronization is uncertain.
            Err(error @ FsError::CommittedDurabilityUncertain { .. }) => {
                let parked = match &error {
                    FsError::CommittedDurabilityUncertain { path, .. } => path.clone(),
                    _ => staged_path,
                };
                return Err(located(error, &parked));
            }
            Err(error) => return Err(error),
        };
        let quarantine_path = self.directory_path.join(&quarantine);
        let destination_path = self.directory_path.join(destination);
        // A failed move back is located by what the failure says: a committed
        // rename left the entry at its original staging name.
        let move_back = || match directory.move_no_replace(&quarantine, &directory, &self.name) {
            Ok(MoveOutcome::Moved) => Ok(()),
            Ok(MoveOutcome::DestinationExists) => Err(located(
                FsError::RecoveryConflict {
                    path: staged_path.clone(),
                },
                &quarantine_path,
            )),
            Err(error @ FsError::CommittedDurabilityUncertain { .. }) => {
                Err(located(error, &staged_path))
            }
            Err(error) => Err(located(error, &quarantine_path)),
        };
        match inspect_entry(
            &self.directory,
            &quarantine_path,
            &quarantine,
            self.identity.kind,
            None,
        ) {
            Ok(Some(found)) if found == self.identity => {}
            Ok(_) => {
                move_back()?;
                return Err(FsError::IdentityChanged { path: staged_path });
            }
            Err(error) => return Err(located(error, &quarantine_path)),
        }
        let outcome = match directory.move_no_replace(&quarantine, &directory, destination) {
            Ok(outcome) => outcome,
            Err(error @ FsError::CommittedDurabilityUncertain { .. }) => {
                return Err(located(error, &destination_path));
            }
            Err(error) => return Err(located(error, &quarantine_path)),
        };
        if outcome == MoveOutcome::Moved {
            match inspect_entry(
                &self.directory,
                &destination_path,
                destination,
                self.identity.kind,
                None,
            ) {
                Ok(Some(found)) if found == self.identity => {}
                Ok(_) => {
                    return Err(located(
                        FsError::IdentityChanged {
                            path: destination_path.clone(),
                        },
                        &destination_path,
                    ));
                }
                Err(error) => return Err(located(error, &destination_path)),
            }
        } else {
            move_back()?;
        }
        Ok(outcome)
    }

    /// Moves the staged inode to another trusted directory without replacing
    /// an occupied destination.
    ///
    /// A destination collision leaves the entry under its current staging name,
    /// so the caller can restore the original source name explicitly.
    ///
    /// # Errors
    ///
    /// Returns [`StagedMoveError`] with the namespace commit state when identity
    /// validation, movement, durability, or recovery fails.
    pub fn move_to(
        &mut self,
        destination_dir: &TrustedDir,
        destination: impl AsRef<OsStr>,
    ) -> Result<MoveOutcome, StagedMoveError> {
        let destination =
            validate_component(destination.as_ref()).map_err(StagedMoveError::BeforeCommit)?;
        let source_dir = TrustedDir {
            path: self.directory_path.clone(),
            file: self
                .directory
                .try_clone()
                .map_err(|source| {
                    io_error(
                        "duplicate staging directory descriptor",
                        &self.directory_path,
                        source,
                    )
                })
                .map_err(StagedMoveError::BeforeCommit)?,
        };
        let original_name = self.name.clone();
        let staged_path = self.directory_path.join(&self.name);
        let quarantine = rename_to_random_quarantine(
            &self.directory,
            &self.directory_path,
            &self.name,
            ".pohunek-move-",
        )
        .map_err(StagedMoveError::BeforeCommit)?
        .ok_or_else(|| FsError::IdentityChanged {
            path: staged_path.clone(),
        })
        .map_err(StagedMoveError::BeforeCommit)?;
        let quarantine_path = self.directory_path.join(&quarantine);
        self.name.clone_from(&quarantine);
        if let Err(source) = durable_sync(&self.directory) {
            let error = FsError::CommittedDurabilityUncertain {
                operation: "move entry to quarantine",
                path: quarantine_path,
                source,
            };
            return Err(self.restore_move_staging(&source_dir, original_name, error));
        }
        let current = inspect_entry(
            &self.directory,
            &quarantine_path,
            &quarantine,
            self.identity.kind,
            None,
        );
        let current = match current {
            Ok(current) => current,
            Err(error) => {
                return Err(self.restore_move_staging(&source_dir, original_name, error));
            }
        };
        if current != Some(self.identity) {
            return Err(
                match self.restore_tracked_name(&source_dir, original_name) {
                    Ok(()) => StagedMoveError::BeforeCommit(FsError::IdentityChanged {
                        path: staged_path,
                    }),
                    Err(error) => error,
                },
            );
        }
        let outcome = match source_dir.move_no_replace(&self.name, destination_dir, destination) {
            Ok(outcome) => outcome,
            Err(source @ FsError::CommittedDurabilityUncertain { .. }) => {
                return Err(StagedMoveError::Committed {
                    path: destination_dir.path.join(destination),
                    source,
                });
            }
            Err(error) => {
                return Err(self.restore_move_staging(&source_dir, original_name, error));
            }
        };
        if outcome == MoveOutcome::DestinationExists {
            self.restore_tracked_name(&source_dir, original_name)?;
            return Ok(outcome);
        }
        let destination_path = destination_dir.path.join(destination);
        if inspect_entry(
            &destination_dir.file,
            &destination_path,
            destination,
            self.identity.kind,
            None,
        )
        .map_err(|source| StagedMoveError::Committed {
            path: destination_path.clone(),
            source,
        })? != Some(self.identity)
        {
            return Err(StagedMoveError::Committed {
                path: destination_path.clone(),
                source: FsError::IdentityChanged {
                    path: destination_path,
                },
            });
        }
        Ok(MoveOutcome::Moved)
    }

    fn restore_tracked_name(
        &mut self,
        source_dir: &TrustedDir,
        original_name: OsString,
    ) -> Result<(), StagedMoveError> {
        let quarantine_path = self.path();
        let staged_path = self.directory_path.join(&original_name);
        match source_dir.move_no_replace(&self.name, source_dir, &original_name) {
            Ok(MoveOutcome::Moved) => {
                self.name = original_name;
                Ok(())
            }
            Ok(MoveOutcome::DestinationExists) => Err(StagedMoveError::RecoveryRequired {
                path: quarantine_path,
                source: FsError::RecoveryConflict { path: staged_path },
            }),
            Err(source @ FsError::CommittedDurabilityUncertain { .. }) => {
                self.name = original_name;
                match inspect_entry(
                    &source_dir.file,
                    &staged_path,
                    &self.name,
                    self.identity.kind,
                    None,
                ) {
                    Ok(Some(identity)) if identity == self.identity => {
                        Err(StagedMoveError::BeforeCommit(source))
                    }
                    _ => Err(StagedMoveError::RecoveryRequired {
                        path: staged_path,
                        source,
                    }),
                }
            }
            Err(source) => Err(StagedMoveError::RecoveryRequired {
                path: quarantine_path,
                source,
            }),
        }
    }

    fn restore_move_staging(
        &mut self,
        source_dir: &TrustedDir,
        original_name: OsString,
        original_error: FsError,
    ) -> StagedMoveError {
        match self.restore_tracked_name(source_dir, original_name) {
            Ok(()) => StagedMoveError::BeforeCommit(original_error),
            Err(error) => error,
        }
    }
}

fn remove_directory_contents(directory: &File, directory_path: &Path) -> FsResult<()> {
    let entries = fs::Dir::read_from(directory).map_err(|source| {
        io_error(
            "open staged directory tree enumeration",
            directory_path,
            source,
        )
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| {
            io_error("enumerate staged directory tree", directory_path, source)
        })?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            names.push(OsStr::from_bytes(bytes).to_os_string());
        }
    }
    for name in names {
        let path = directory_path.join(&name);
        let stat = fs::statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|source| io_error("inspect staged tree entry", &path, source))?;
        let actual = FileType::from_raw_mode(stat.st_mode);
        let kind = match actual {
            FileType::RegularFile => EntryKind::RegularFile,
            FileType::Directory => EntryKind::Directory,
            FileType::Socket => EntryKind::Socket,
            FileType::Symlink => EntryKind::Symlink,
            _ => {
                return Err(FsError::UnsafeType {
                    path,
                    expected: EntryKind::RegularFile,
                    actual: file_type_name(actual),
                });
            }
        };
        let identity = validate_stat(&stat, &path, kind, None)?;
        if kind == EntryKind::Directory {
            let child = File::from(
                open_directory_at(directory, &name)
                    .map_err(|source| io_error("open staged tree directory", &path, source))?,
            );
            if validate_fd_base(&child, &path, EntryKind::Directory)? != identity {
                return Err(FsError::IdentityChanged { path });
            }
            remove_directory_contents(&child, &path)?;
        }
        if inspect_entry(directory, &path, &name, kind, None)? != Some(identity) {
            return Err(FsError::IdentityChanged { path });
        }
        let flags = if kind == EntryKind::Directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        fs::unlinkat(directory, &name, flags)
            .map_err(|source| io_error("remove staged tree entry", &path, source))?;
    }
    durable_sync(directory)
        .map_err(|source| io_error("synchronize staged directory tree", directory_path, source))
}

fn move_to_random_quarantine(
    directory: &File,
    directory_path: &Path,
    source_name: &OsStr,
    prefix: &str,
) -> FsResult<Option<OsString>> {
    let quarantine = rename_to_random_quarantine(directory, directory_path, source_name, prefix)?;
    if let Some(name) = quarantine.as_ref() {
        durable_sync(directory).map_err(|source| FsError::CommittedDurabilityUncertain {
            operation: "move entry to quarantine",
            path: directory_path.join(name),
            source,
        })?;
    }
    Ok(quarantine)
}

fn rename_to_random_quarantine(
    directory: &File,
    directory_path: &Path,
    source_name: &OsStr,
    prefix: &str,
) -> FsResult<Option<OsString>> {
    for _ in 0..STAGING_NAME_ATTEMPTS {
        let quarantine = random_staging_name(prefix)?;
        match fs::renameat_with(
            directory,
            source_name,
            directory,
            &quarantine,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return Ok(Some(quarantine)),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(rustix::io::Errno::EXIST) => {}
            Err(source) => {
                return Err(io_error(
                    "move entry to quarantine",
                    &directory_path.join(source_name),
                    source,
                ));
            }
        }
    }
    Err(FsError::Io {
        operation: "allocate quarantine name",
        path: directory_path.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "quarantine name collision budget exhausted",
        ),
    })
}

/// Durably synchronizes an open file descriptor.
///
/// On Apple platforms this uses `F_FULLFSYNC`; other Unix platforms use `fsync`.
///
/// # Errors
///
/// Returns [`FsError`] when the operating system cannot complete synchronization.
pub fn sync_file(file: &File) -> FsResult<()> {
    durable_sync(file).map_err(|source| FsError::Io {
        operation: "durably synchronize file",
        path: PathBuf::from("<open file descriptor>"),
        source,
    })
}

/// Whether `path` has the spelling the trusted walk accepts: absolute, with no
/// `//`, `/./`, trailing `/` or `/.`, and no `..` component.
///
/// This is the trusted walk's own spelling check, not a second copy of it, so a
/// caller that tests a path with it before [`TrustedDir::open_absolute_owner_safe`]
/// agrees with the walk on every path.
#[must_use]
pub fn is_normalized_absolute_path(path: &Path) -> bool {
    absolute_components(path).is_ok()
}

fn absolute_components(path: &Path) -> FsResult<Vec<&OsStr>> {
    let raw = path.as_os_str().as_bytes();
    if raw == b"/"
        || raw.windows(2).any(|window| window == b"//")
        || raw.windows(3).any(|window| window == b"/./")
        || raw.ends_with(b"/.")
        || raw.ends_with(b"/")
    {
        return Err(FsError::InvalidAbsolutePath {
            path: path.to_path_buf(),
        });
    }
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(FsError::InvalidAbsolutePath {
            path: path.to_path_buf(),
        });
    }
    components
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err(FsError::InvalidAbsolutePath {
                path: path.to_path_buf(),
            }),
        })
        .collect()
}

fn validate_component(name: &OsStr) -> FsResult<&OsStr> {
    let mut components = Path::new(name).components();
    if matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none() {
        Ok(name)
    } else {
        Err(FsError::InvalidComponent {
            name: name.to_os_string(),
        })
    }
}

fn random_staging_name(prefix: &str) -> FsResult<OsString> {
    let mut random = [0_u8; STAGING_RANDOM_BYTES];
    getrandom::getrandom(&mut random).map_err(|source| FsError::Io {
        operation: "generate trusted staging name",
        path: PathBuf::from("<random staging name>"),
        source: io::Error::other(source.to_string()),
    })?;
    let mut name = String::with_capacity(prefix.len() + random.len() * 2);
    name.push_str(prefix);
    for byte in random {
        use std::fmt::Write as _;
        write!(name, "{byte:02x}").expect("writing hexadecimal to String cannot fail");
    }
    Ok(name.into())
}

fn validate_mode(mode: u32) -> FsResult<()> {
    if mode & !MODE_MASK == 0 {
        Ok(())
    } else {
        Err(FsError::InvalidMode { mode })
    }
}

#[cfg(target_os = "linux")]
fn mode_from_raw(mode: u32) -> Mode {
    Mode::from_bits_truncate(mode)
}

#[cfg(not(target_os = "linux"))]
fn mode_from_raw(mode: u32) -> Mode {
    let native = mode
        .try_into()
        .expect("validated Unix permission bits fit the native mode type");
    Mode::from_bits_truncate(native)
}

fn open_directory_at(
    parent: &File,
    name: &OsStr,
) -> Result<rustix::fd::OwnedFd, rustix::io::Errno> {
    fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
}

#[cfg(target_os = "linux")]
fn bind_unix_listener_with_mode(
    path: &Path,
    _mode: u32,
) -> io::Result<std::os::unix::net::UnixListener> {
    std::os::unix::net::UnixListener::bind(path)
}

#[cfg(not(target_os = "linux"))]
fn bind_unix_listener_with_mode(
    path: &Path,
    _mode: u32,
) -> io::Result<std::os::unix::net::UnixListener> {
    std::os::unix::net::UnixListener::bind(path)
}

#[cfg(target_os = "linux")]
fn set_random_staging_mode_at(
    directory: &File,
    name: &OsStr,
    path: &Path,
    expected: EntryIdentity,
    mode: u32,
) -> FsResult<()> {
    set_entry_mode_at(directory, name, path, expected, mode)
}

#[cfg(not(target_os = "linux"))]
fn set_random_staging_mode_at(
    directory: &File,
    name: &OsStr,
    path: &Path,
    expected: EntryIdentity,
    mode: u32,
) -> FsResult<()> {
    use std::os::unix::fs::PermissionsExt as _;

    if inspect_entry(directory, path, name, EntryKind::Socket, None)? != Some(expected) {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    // Darwin cannot open a pathname socket for fchmod. The random name lives
    // inside a retained owner-private directory, and descriptor-relative
    // identity checks fence the pathname mutation before atomic publication.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|source| io_error("set staged Unix socket mode", path, source))?;
    if inspect_entry(directory, path, name, EntryKind::Socket, Some(mode))? != Some(expected) {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn prepare_random_staging_directory_mode(
    directory: &File,
    name: &OsStr,
    path: &Path,
    mode: u32,
) -> FsResult<()> {
    let identity =
        inspect_entry(directory, path, name, EntryKind::Directory, None)?.ok_or_else(|| {
            FsError::IdentityChanged {
                path: path.to_path_buf(),
            }
        })?;
    set_random_staging_mode_at(directory, name, path, identity, mode)
}

#[cfg(not(target_os = "linux"))]
fn prepare_random_staging_directory_mode(
    directory: &File,
    name: &OsStr,
    path: &Path,
    mode: u32,
) -> FsResult<()> {
    let identity =
        inspect_entry(directory, path, name, EntryKind::Directory, None)?.ok_or_else(|| {
            FsError::IdentityChanged {
                path: path.to_path_buf(),
            }
        })?;
    // An owner-masking umask can leave the new directory without owner search
    // permission, and without `O_PATH` it cannot be opened to `fchmod` it.
    // The random name lives inside a retained owner-private directory;
    // `AT_SYMLINK_NOFOLLOW` never redirects through a link, and the identity
    // re-check fences a replaced entry before the directory is opened.
    fs::chmodat(
        directory,
        name,
        mode_from_raw(mode),
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|source| io_error("set trusted directory staging mode", path, source))?;
    if inspect_entry(directory, path, name, EntryKind::Directory, Some(mode))? != Some(identity) {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_entry_mode_at(
    directory: &File,
    name: &OsStr,
    path: &Path,
    expected: EntryIdentity,
    mode: u32,
) -> FsResult<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::PermissionsExt as _;

    let descriptor = File::from(
        fs::openat(
            directory,
            name,
            OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|source| io_error("open inode-bound entry for chmod", path, source))?,
    );
    let opened = validate_fd(&descriptor, path, expected.kind, None)?;
    if opened != expected {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    // The descriptor remains open, so its procfs link cannot be redirected by
    // pathname replacement or descriptor-number reuse during this operation.
    let proc_path = PathBuf::from("/proc/self/fd").join(descriptor.as_raw_fd().to_string());
    std::fs::set_permissions(&proc_path, std::fs::Permissions::from_mode(mode))
        .map_err(|source| io_error("set inode-bound entry mode", path, source))?;
    let changed = validate_fd(&descriptor, path, expected.kind, Some(mode))?;
    if changed != expected {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_entry_mode_at(
    directory: &File,
    name: &OsStr,
    path: &Path,
    expected: EntryIdentity,
    mode: u32,
) -> FsResult<()> {
    if expected.kind == EntryKind::Socket {
        return Err(FsError::Io {
            operation: "set socket mode through a retained descriptor",
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "socket mode must be established atomically at bind time",
            ),
        });
    }
    let flags = OFlags::RDONLY
        | OFlags::CLOEXEC
        | OFlags::NOFOLLOW
        | if expected.kind == EntryKind::Directory {
            OFlags::DIRECTORY
        } else {
            OFlags::empty()
        };
    let descriptor = File::from(
        fs::openat(directory, name, flags, Mode::empty())
            .map_err(|source| io_error("open inode-bound entry for chmod", path, source))?,
    );
    let opened = validate_fd(&descriptor, path, expected.kind, None)?;
    if opened != expected {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    fs::fchmod(&descriptor, mode_from_raw(mode))
        .map_err(|source| io_error("set inode-bound entry mode", path, source))?;
    let changed = validate_fd(&descriptor, path, expected.kind, Some(mode))?;
    if changed != expected {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn inspect_entry(
    directory: &File,
    path: &Path,
    name: &OsStr,
    kind: EntryKind,
    mode: Option<u32>,
) -> FsResult<Option<EntryIdentity>> {
    inspect_entry_links(directory, path, name, kind, mode, Links::Named)
}

fn inspect_entry_links(
    directory: &File,
    path: &Path,
    name: &OsStr,
    kind: EntryKind,
    mode: Option<u32>,
    links: Links,
) -> FsResult<Option<EntryIdentity>> {
    let stat = match fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(source) => return Err(io_error("inspect trusted entry", path, source)),
    };
    validate_stat_links(&stat, path, kind, mode, links).map(Some)
}

fn inspect_entry_generation(
    directory: &File,
    path: &Path,
    name: &OsStr,
    kind: EntryKind,
    mode: Option<u32>,
) -> FsResult<Option<EntryGeneration>> {
    if let Some(source) = injected_inspection_failure() {
        return Err(io_error("inspect trusted entry generation", path, source));
    }
    let stat = match fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(source) => return Err(io_error("inspect trusted entry generation", path, source)),
    };
    let identity = validate_stat(&stat, path, kind, mode)?;
    Ok(Some(EntryGeneration {
        identity,
        size: i128::from(stat.st_size),
        change_seconds: i128::from(stat.st_ctime),
        change_nanoseconds: i128::from(stat.st_ctime_nsec),
    }))
}

fn require_entry_generation(
    directory: &File,
    path: &Path,
    name: &OsStr,
    kind: EntryKind,
    mode: Option<u32>,
    expected: EntryIdentity,
) -> FsResult<EntryGeneration> {
    let generation =
        inspect_entry_generation(directory, path, name, kind, mode)?.ok_or_else(|| {
            FsError::IdentityChanged {
                path: path.to_path_buf(),
            }
        })?;
    if generation.identity != expected {
        return Err(FsError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(generation)
}

fn validate_fd(
    file: &File,
    path: &Path,
    kind: EntryKind,
    mode: Option<u32>,
) -> FsResult<EntryIdentity> {
    validate_fd_links(file, path, kind, mode, Links::Named)
}

fn validate_fd_links(
    file: &File,
    path: &Path,
    kind: EntryKind,
    mode: Option<u32>,
    links: Links,
) -> FsResult<EntryIdentity> {
    let stat =
        fs::fstat(file).map_err(|source| io_error("inspect trusted descriptor", path, source))?;
    let identity = validate_stat_links(&stat, path, kind, mode, links)?;
    #[cfg(target_os = "macos")]
    validate_private_acl(file, path)?;
    Ok(identity)
}

#[cfg(target_os = "macos")]
pub(crate) fn validate_private_acl(file: &File, path: &Path) -> FsResult<()> {
    let grants = acl_grants_access(file)
        .map_err(|source| io_error("inspect trusted entry ACL", path, source))?;
    if grants {
        Err(FsError::UnsafeAcl {
            path: path.to_path_buf(),
        })
    } else {
        Ok(())
    }
}

/// ACL permission bits that let a principal change a file or its metadata:
/// write data, delete, append, write attributes, write extended attributes,
/// write security, and change owner.
#[cfg(target_os = "macos")]
const ACL_FILE_CHANGE_PERMISSIONS: u32 =
    (1 << 2) | (1 << 4) | (1 << 5) | (1 << 8) | (1 << 10) | (1 << 12) | (1 << 13);

/// Whether an ACL entry of `file` grants anyone the right to change it.
///
/// This is the check for a public file that others may read but not rewrite.
/// Deny entries (and `everyone deny delete`) never grant access, and an allow
/// entry for reading or executing is harmless; only an allow entry carrying a
/// change permission counts. An unknown tag is treated as granting, fail
/// closed.
///
/// # Errors
///
/// Returns the I/O error of an ACL query that failed for a reason other than
/// an absent ACL.
#[cfg(target_os = "macos")]
pub fn acl_grants_change(file: &File) -> io::Result<bool> {
    use std::os::fd::AsFd as _;

    // Only a missing ACL (`ENOENT`, read as empty by the wrapper) means none;
    // any other error means the ACL could not be determined and fails closed.
    let acl = calcifer_macos_acl::read_acl(file.as_fd())?;
    Ok(acl.entries.iter().any(|entry| match entry.tag {
        calcifer_macos_acl::TAG_DENY => false,
        calcifer_macos_acl::TAG_ALLOW => entry.permissions & ACL_FILE_CHANGE_PERMISSIONS != 0,
        _ => true,
    }))
}

/// Without ACLs no entry grants anything.
#[cfg(not(target_os = "macos"))]
pub fn acl_grants_change(_file: &File) -> io::Result<bool> {
    Ok(false)
}

/// Whether the ACL of `file` is anything other than a deny-only list.
///
/// This is the check for a private file: a deny-only ACL (macOS commonly puts
/// `everyone deny delete` on home directories) cannot widen access beyond the
/// mode bits, while any allow entry, unknown tag or ACL header flag counts as
/// granting, fail closed.
///
/// # Errors
///
/// Returns the I/O error of an ACL query that failed for a reason other than
/// an absent ACL; callers must treat it as unsafe.
#[cfg(target_os = "macos")]
pub fn acl_grants_access(file: &File) -> io::Result<bool> {
    use std::os::fd::AsFd as _;

    let acl = calcifer_macos_acl::read_acl(file.as_fd())?;
    Ok(!acl_is_deny_only(&acl))
}

/// Without ACLs no entry grants anything.
#[cfg(not(target_os = "macos"))]
pub fn acl_grants_access(_file: &File) -> io::Result<bool> {
    Ok(false)
}

#[cfg(target_os = "macos")]
fn acl_is_deny_only(acl: &calcifer_macos_acl::Acl) -> bool {
    // macOS commonly puts `everyone deny delete` on home directories. A
    // deny-only ACL cannot grant access beyond the mode bits, unlike allow or
    // unknown entries, which remain rejected fail-closed.
    acl.flags == 0
        && acl
            .entries
            .iter()
            .all(|entry| entry.tag == calcifer_macos_acl::TAG_DENY)
}

#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "keeps ACL validation call sites identical across supported Unix targets"
)]
pub(crate) fn validate_private_acl(_file: &File, _path: &Path) -> FsResult<()> {
    Ok(())
}

fn validate_fd_base(file: &File, path: &Path, kind: EntryKind) -> FsResult<EntryIdentity> {
    let stat =
        fs::fstat(file).map_err(|source| io_error("inspect trusted descriptor", path, source))?;
    let actual = FileType::from_raw_mode(stat.st_mode);
    if !kind.matches(actual) {
        return Err(FsError::UnsafeType {
            path: path.to_path_buf(),
            expected: kind,
            actual: file_type_name(actual),
        });
    }
    if stat.st_nlink == 0 {
        return Err(FsError::UnsafeLinkCount {
            path: path.to_path_buf(),
            actual: 0,
        });
    }
    Ok(identity_from_stat(&stat, kind))
}

fn validate_fd_owner(file: &File, path: &Path) -> FsResult<()> {
    let stat =
        fs::fstat(file).map_err(|source| io_error("inspect trusted descriptor", path, source))?;
    let expected = rustix::process::geteuid().as_raw();
    let actual = stat_uid(&stat);
    if actual == expected {
        Ok(())
    } else {
        Err(FsError::UnsafeOwner {
            path: path.to_path_buf(),
            actual,
            expected,
        })
    }
}

fn validate_stat(
    stat: &Stat,
    path: &Path,
    kind: EntryKind,
    mode: Option<u32>,
) -> FsResult<EntryIdentity> {
    validate_stat_links(stat, path, kind, mode, Links::Named)
}

fn validate_stat_links(
    stat: &Stat,
    path: &Path,
    kind: EntryKind,
    mode: Option<u32>,
    links: Links,
) -> FsResult<EntryIdentity> {
    let actual_type = FileType::from_raw_mode(stat.st_mode);
    if !kind.matches(actual_type) {
        return Err(FsError::UnsafeType {
            path: path.to_path_buf(),
            expected: kind,
            actual: file_type_name(actual_type),
        });
    }
    let expected_uid = rustix::process::geteuid().as_raw();
    let actual_uid = stat_uid(stat);
    if actual_uid != expected_uid {
        return Err(FsError::UnsafeOwner {
            path: path.to_path_buf(),
            actual: actual_uid,
            expected: expected_uid,
        });
    }
    if let Some(expected) = mode {
        let actual = stat_mode(stat);
        if actual != expected {
            return Err(FsError::UnsafeMode {
                path: path.to_path_buf(),
                actual,
                expected,
            });
        }
    }
    let actual_links = stat_links(stat);
    let links_are_safe = match (kind, links) {
        (EntryKind::RegularFile, Links::Named) => actual_links == 1,
        (EntryKind::RegularFile, Links::MayBeUnlinked) => actual_links <= 1,
        _ => actual_links != 0,
    };
    if !links_are_safe {
        return Err(FsError::UnsafeLinkCount {
            path: path.to_path_buf(),
            actual: actual_links,
        });
    }
    Ok(identity_from_stat(stat, kind))
}

fn identity_from_stat(stat: &Stat, kind: EntryKind) -> EntryIdentity {
    EntryIdentity {
        device: stat_device(stat),
        inode: stat_inode(stat),
        kind,
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn stat_uid(stat: &Stat) -> u32 {
    stat.st_uid
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn stat_gid(stat: &Stat) -> u32 {
    stat.st_gid
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn stat_gid(stat: &Stat) -> u32 {
    stat.st_gid
        .try_into()
        .expect("native gid fits the portable identity type")
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn stat_uid(stat: &Stat) -> u32 {
    stat.st_uid
        .try_into()
        .expect("native uid fits the portable identity type")
}

#[cfg(target_os = "linux")]
fn stat_mode(stat: &Stat) -> u32 {
    Mode::from_raw_mode(stat.st_mode).as_raw_mode() & MODE_MASK
}

#[cfg(not(target_os = "linux"))]
fn stat_mode(stat: &Stat) -> u32 {
    u32::from(Mode::from_raw_mode(stat.st_mode).as_raw_mode()) & MODE_MASK
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::useless_conversion,
    reason = "nlink_t is u64 on x86_64 but u32 on aarch64 glibc; one portable conversion"
)]
fn stat_links(stat: &Stat) -> u64 {
    stat.st_nlink.into()
}

#[cfg(not(target_os = "linux"))]
fn stat_links(stat: &Stat) -> u64 {
    stat.st_nlink.into()
}

#[cfg(target_os = "linux")]
fn stat_device(stat: &Stat) -> u64 {
    stat.st_dev
}

#[cfg(not(target_os = "linux"))]
fn stat_device(stat: &Stat) -> u64 {
    stat.st_dev
        .try_into()
        .expect("native device number fits the portable identity type")
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn stat_inode(stat: &Stat) -> u64 {
    stat.st_ino
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn stat_inode(stat: &Stat) -> u64 {
    stat.st_ino.into()
}

fn file_type_name(kind: FileType) -> &'static str {
    match kind {
        FileType::RegularFile => "regular file",
        FileType::Directory => "directory",
        FileType::Symlink => "symbolic link",
        FileType::Fifo => "FIFO",
        FileType::Socket => "socket",
        FileType::CharacterDevice => "character device",
        FileType::BlockDevice => "block device",
        FileType::Unknown => "unknown entry",
    }
}

/// Quarantine prefix of an original displaced by [`TrustedDir::replace_file_displacing`].
const DISPLACED_ORIGINAL_PREFIX: &str = ".pohunek-displaced-";

/// Moves a displaced original back after a failed activation and reports the
/// failure with the entry's true final location when it cannot be restored.
fn restore_displaced_after(
    displaced: Option<StagedEntry>,
    destination: &OsStr,
    cause: FsError,
) -> DisplacingReplaceError {
    let Some(staged) = displaced else {
        return DisplacingReplaceError::BeforeCommit(cause);
    };
    match staged.restore(destination) {
        Ok(MoveOutcome::Moved) => DisplacingReplaceError::BeforeCommit(cause),
        Ok(_) => DisplacingReplaceError::RecoveryRequired {
            quarantine: staged.path(),
            source: cause,
        },
        Err(error) => DisplacingReplaceError::RecoveryRequired {
            quarantine: error
                .recovery_path()
                .map_or_else(|| staged.path(), Path::to_path_buf),
            source: error,
        },
    }
}

/// Quarantine name of an entry parked while [`StagedEntry::restore`] verifies it.
const RESTORE_PREFIX: &str = ".pohunek-restore-";

/// Quarantine name [`StagedEntry::remove`] gives an entry right before it
/// unlinks it. An entry of this name outlives the removal only when the
/// process stops between the rename and the unlink; its owner may sweep it.
pub const REMOVE_QUARANTINE_PREFIX: &str = ".pohunek-remove-";

/// Every name prefix the primitives in this module give to a quarantined,
/// staged, or stale entry, so tools can recognize leftovers of an interrupted
/// operation. A test keeps this list equal to the prefixes used in the source.
pub const QUARANTINE_NAME_PREFIXES: &[&str] = &[
    ".pohunek-dir-",
    ".pohunek-socket-stale-",
    ".pohunek-file-stale-",
    ".pohunek-replace-stale-",
    ".pohunek-remove-",
    ".pohunek-restore-",
    ".pohunek-move-",
    ".pohunek-displaced-",
];

/// Test hook called with the seam's name.
#[cfg(test)]
type DisplaceHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
thread_local! {
    /// Test seam run at the `"gap"` between the displacement and the activation
    /// rename, and at `"activated"` right after the rename.
    static DISPLACE_HOOK: std::cell::RefCell<Option<DisplaceHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn run_displace_hook(point: &str) {
    DISPLACE_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(point);
        }
    });
}

fn lock_nonblocking(file: &File, path: &Path) -> FsResult<()> {
    match fs::flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(()),
        Err(source) if source == rustix::io::Errno::AGAIN => Err(FsError::LockContended {
            path: path.to_path_buf(),
        }),
        Err(source) => Err(io_error("acquire advisory lock", path, source)),
    }
}

#[cfg(target_vendor = "apple")]
fn durable_sync(file: &File) -> io::Result<()> {
    if let Some(error) = injected_sync_failure() {
        return Err(error);
    }
    fs::fcntl_fullfsync(file).map_err(Into::into)
}

#[cfg(not(target_vendor = "apple"))]
fn durable_sync(file: &File) -> io::Result<()> {
    if let Some(error) = injected_sync_failure() {
        return Err(error);
    }
    fs::fsync(file).map_err(Into::into)
}

#[cfg(test)]
std::thread_local! {
    static NEXT_SYNC_FAILURE: std::cell::RefCell<Option<(usize, io::ErrorKind)>> = const {
        std::cell::RefCell::new(None)
    };
    static NEXT_MOVE_FAILURE: std::cell::RefCell<Option<io::ErrorKind>> = const {
        std::cell::RefCell::new(None)
    };
    static NEXT_INSPECTION_FAILURE: std::cell::RefCell<Option<(usize, io::ErrorKind)>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(test)]
fn injected_move_failure() -> Option<io::Error> {
    NEXT_MOVE_FAILURE.with(|slot| slot.borrow_mut().take().map(io::Error::from))
}

#[cfg(not(test))]
const fn injected_move_failure() -> Option<io::Error> {
    None
}

#[cfg(test)]
fn injected_inspection_failure() -> Option<io::Error> {
    NEXT_INSPECTION_FAILURE.with(|slot| {
        let mut pending = slot.borrow_mut();
        let (remaining, kind) = pending.as_mut()?;
        if *remaining == 0 {
            let kind = *kind;
            pending.take();
            Some(io::Error::from(kind))
        } else {
            *remaining -= 1;
            None
        }
    })
}

#[cfg(not(test))]
const fn injected_inspection_failure() -> Option<io::Error> {
    None
}

#[cfg(test)]
fn injected_sync_failure() -> Option<io::Error> {
    NEXT_SYNC_FAILURE.with(|slot| {
        let mut pending = slot.borrow_mut();
        let (remaining, kind) = pending.as_mut()?;
        if *remaining == 0 {
            let kind = *kind;
            pending.take();
            Some(io::Error::from(kind))
        } else {
            *remaining -= 1;
            None
        }
    })
}

#[cfg(not(test))]
const fn injected_sync_failure() -> Option<io::Error> {
    None
}

/// An action a test runs when a read reaches the given stage.
#[cfg(test)]
type ReadInterleave = (ReadStage, Box<dyn FnOnce()>);

#[cfg(test)]
std::thread_local! {
    static READ_INTERLEAVES: std::cell::RefCell<std::collections::VecDeque<ReadInterleave>> =
        std::cell::RefCell::new(std::collections::VecDeque::new());
}

/// Runs the next queued test action if it is waiting for `stage`.
#[cfg(test)]
fn run_read_interleave(stage: ReadStage) {
    let action = READ_INTERLEAVES.with(|queue| {
        let mut queue = queue.borrow_mut();
        if queue.front().is_some_and(|(waiting, _)| *waiting == stage) {
            queue.pop_front().map(|(_, action)| action)
        } else {
            None
        }
    });
    if let Some(action) = action {
        action();
    }
}

#[cfg(not(test))]
const fn run_read_interleave(_stage: ReadStage) {}

fn io_error(operation: &'static str, path: &Path, source: impl Into<io::Error>) -> FsError {
    FsError::Io {
        operation,
        path: path.to_path_buf(),
        source: source.into(),
    }
}

fn committed_error(operation: &'static str, path: &Path, error: FsError) -> FsError {
    let source = match error {
        FsError::Io { source, .. } | FsError::CommittedDurabilityUncertain { source, .. } => source,
        other => io::Error::other(other),
    };
    FsError::CommittedDurabilityUncertain {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::sync::{Arc, Barrier};

    const DIRECTORY_MODE: u32 = 0o700;
    const FILE_MODE: u32 = 0o600;
    #[cfg(target_os = "macos")]
    const WRITABLE_ACL: &str =
        "everyone allow read,write,execute,delete,append,readattr,writeattr,readextattr,writeextattr,readsecurity";
    #[cfg(target_os = "macos")]
    const DENY_ONLY_ACL: &str = "everyone deny delete";
    #[cfg(target_os = "macos")]
    const WRITABLE_INHERITABLE_ACL: &str =
        "everyone allow read,write,execute,delete,append,readattr,writeattr,readextattr,writeextattr,readsecurity,file_inherit,directory_inherit";

    fn trusted_root() -> (tempfile::TempDir, TrustedDir) {
        let temporary = pohunek_test_support::tempdir().expect("create temporary directory");
        let canonical_path = fs::canonicalize(temporary.path()).expect("canonicalize test root");
        fs::set_permissions(&canonical_path, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set temporary directory permissions");
        let trusted = TrustedDir::open_absolute(&canonical_path, DIRECTORY_MODE)
            .expect("open trusted temporary directory");
        (temporary, trusted)
    }

    /// A command for `program` that starts with an empty environment in the
    /// private directory `cwd`, so no host variable or working directory
    /// reaches the child.
    fn scrubbed_command(program: &str, cwd: &std::path::Path) -> std::process::Command {
        let mut command = std::process::Command::new(program);
        command.env_clear().current_dir(cwd);
        command
    }

    /// Runs `chmod +a` on `path` with the native macOS tool.
    #[cfg(target_os = "macos")]
    fn add_acl(path: &std::path::Path, acl: &str) {
        let cwd = if path.is_dir() {
            path
        } else {
            path.parent().expect("an ACL fixture file has a parent")
        };
        let status = scrubbed_command("/bin/chmod", cwd)
            .args(["+a", acl])
            .arg(path)
            .status()
            .expect("run native ACL fixture command");
        assert!(status.success(), "native ACL fixture command must succeed");
    }

    #[test]
    fn ancestor_validation_accepts_a_private_directory_and_creates_nothing() {
        let temporary = pohunek_test_support::tempdir().expect("create fixture root");
        // Canonical: the macOS temporary directory sits below the `/var` symlink,
        // which the ancestor policy refuses.
        let root = fs::canonicalize(temporary.path()).expect("canonicalize fixture root");
        fs::set_permissions(&root, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture root mode");
        let missing = root.join("missing");

        TrustedDir::open_absolute_ancestor(&root).expect("private ancestor");
        let error = TrustedDir::open_absolute_ancestor(&missing).expect_err("missing");

        assert_eq!(error.io_kind(), Some(io::ErrorKind::NotFound));
        assert!(
            !missing.exists(),
            "validation must not create the directory"
        );
    }

    #[test]
    fn ancestor_validation_rejects_writable_and_symlinked_directories() {
        let temporary = pohunek_test_support::tempdir().expect("create fixture root");
        // Canonical: the macOS temporary directory sits below the `/var` symlink,
        // which the ancestor policy refuses.
        let root = fs::canonicalize(temporary.path()).expect("canonicalize fixture root");
        fs::set_permissions(&root, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture root mode");
        let open = root.join("open");
        fs::create_dir(&open).expect("create directory");
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).expect("make world-writable");
        let link = root.join("link");
        std::os::unix::fs::symlink(&root, &link).expect("create symlink");

        assert!(matches!(
            TrustedDir::open_absolute_ancestor(&open),
            Err(FsError::UnsafeMode { .. })
        ));
        TrustedDir::open_absolute_ancestor(&link).expect_err("a symlinked ancestor is refused");
    }

    #[test]
    fn absolute_and_child_directories_reject_symlinks_and_wrong_modes() {
        let (temporary, trusted) = trusted_root();
        let child = trusted
            .open_or_create_child("child", DIRECTORY_MODE)
            .expect("create trusted child");
        assert_eq!(
            fs::metadata(temporary.path().join("child"))
                .expect("inspect child")
                .mode()
                & MODE_MASK,
            DIRECTORY_MODE
        );
        drop(child);

        std::os::unix::fs::symlink("child", temporary.path().join("link"))
            .expect("create directory symlink");
        trusted
            .open_child("link", DIRECTORY_MODE)
            .expect_err("directory symlink must be rejected");
        TrustedDir::open_absolute(temporary.path().join("link"), DIRECTORY_MODE)
            .expect_err("absolute symlink component must be rejected");

        trusted
            .open_or_create_child("space and Unicode ž", DIRECTORY_MODE)
            .expect("create portable non-ASCII child");

        fs::set_permissions(
            temporary.path().join("child"),
            fs::Permissions::from_mode(0o755),
        )
        .expect("widen child mode");
        assert!(matches!(
            trusted.open_child("child", DIRECTORY_MODE),
            Err(FsError::UnsafeMode { .. })
        ));
    }

    #[test]
    fn absolute_tree_rejects_an_unsafe_application_owned_ancestor() {
        let (_temporary, trusted) = trusted_root();
        let ancestor = trusted.path().join("ancestor");
        let leaf = ancestor.join("leaf");
        fs::create_dir(&ancestor).expect("create ancestor");
        fs::create_dir(&leaf).expect("create leaf");
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o775))
            .expect("make ancestor group-writable");
        fs::set_permissions(&leaf, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set private leaf");

        assert!(matches!(
            TrustedDir::open_absolute(&leaf, DIRECTORY_MODE),
            Err(FsError::UnsafeMode { path, .. }) if path == ancestor
        ));
    }

    #[test]
    fn absolute_tree_accepts_safe_shared_intermediates_below_a_private_home() {
        let (_temporary, trusted) = trusted_root();
        let home = trusted.path().join("home");
        let local = home.join(".local");
        let share = local.join("share");
        let application = share.join("pohunek");
        fs::create_dir(&home).expect("create private home");
        fs::create_dir(&local).expect("create shared local directory");
        fs::create_dir(&share).expect("create shared data directory");
        fs::create_dir(&application).expect("create private application directory");
        fs::set_permissions(&home, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set private home mode");
        fs::set_permissions(&local, fs::Permissions::from_mode(0o755))
            .expect("set local directory mode");
        fs::set_permissions(&share, fs::Permissions::from_mode(0o755))
            .expect("set data directory mode");
        fs::set_permissions(&application, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set private application mode");

        TrustedDir::open_absolute(&application, DIRECTORY_MODE)
            .expect("safe XDG intermediates below a private home are accepted");
    }

    #[test]
    fn directory_sync_failure_is_explicit_before_the_final_name_is_published() {
        let (temporary, trusted) = trusted_root();
        NEXT_SYNC_FAILURE.with(|slot| {
            *slot.borrow_mut() = Some((0, io::ErrorKind::StorageFull));
        });

        assert!(matches!(
            trusted.open_or_create_child("child", DIRECTORY_MODE),
            Err(FsError::CommittedDurabilityUncertain { .. })
        ));
        assert!(!temporary.path().join("child").exists());
    }

    /// Seconds the inheriting child sleeps; it is killed as soon as the check ends.
    const CHILD_HOLD_SECONDS: &str = "30";

    #[test]
    fn lock_is_exclusive_across_separate_directory_descriptors() {
        let (_temporary, first) = trusted_root();
        let second = TrustedDir::open_absolute(&first.path, DIRECTORY_MODE)
            .expect("open second directory descriptor");
        let lock = first
            .acquire_lock("state.lock", FILE_MODE)
            .expect("acquire first lock");
        assert!(matches!(
            second.acquire_lock("state.lock", FILE_MODE),
            Err(FsError::LockContended { .. })
        ));
        drop(lock);
        second
            .acquire_lock("state.lock", FILE_MODE)
            .expect("acquire released lock");
    }

    /// Acquire-drop-reacquire cycles run while a sibling thread keeps spawning.
    const SPAWN_RACE_CYCLES: usize = 300;

    /// A process spawned while a lock descriptor is open holds a copy of it
    /// until its own `exec`, so closing the descriptor alone would leave the
    /// lock held after the guard is dropped.
    #[test]
    fn a_dropped_lock_is_free_while_a_sibling_thread_keeps_spawning() {
        let (temporary, root) = trusted_root();
        crate::test_spawn::while_a_sibling_spawns(temporary.path(), |sibling| {
            sibling.repeat_while_spawning(SPAWN_RACE_CYCLES, |cycle| {
                let outcome = root
                    .acquire_lock("race.lock", FILE_MODE)
                    .map(drop)
                    .and_then(|()| root.lock_file("race-file.lock", FILE_MODE, LockKind::Exclusive))
                    .map(drop)
                    .and_then(|()| root.acquire_lock("race.lock", FILE_MODE))
                    .and_then(|lock| {
                        drop(lock);
                        root.lock_file("race-file.lock", FILE_MODE, LockKind::Exclusive)
                    });
                if let Err(error) = outcome {
                    panic!("cycle {cycle}: a dropped lock was still held: {error:?}");
                }
            });
        });
    }

    /// A duplicate of a lock descriptor shares its open file description, as a
    /// forked child's inherited copy does until it execs.
    #[test]
    fn dropping_a_lock_releases_it_while_a_duplicate_descriptor_stays_open() {
        let (_temporary, first) = trusted_root();
        let second = TrustedDir::open_absolute(&first.path, DIRECTORY_MODE)
            .expect("open second directory descriptor");

        let file_lock = first
            .lock_file("dup.lock", FILE_MODE, LockKind::Exclusive)
            .expect("acquire file lock");
        let inherited = file_lock.inherited_copy();
        drop(file_lock);
        second
            .lock_file("dup.lock", FILE_MODE, LockKind::Exclusive)
            .expect("a surviving duplicate must not keep the released file lock held");
        drop(inherited);

        let directory_lock = first
            .acquire_lock("dup-dir.lock", FILE_MODE)
            .expect("acquire directory lock");
        let inherited = directory_lock.inherited_copies();
        drop(directory_lock);
        second
            .acquire_lock("dup-dir.lock", FILE_MODE)
            .expect("surviving duplicates must not keep the released directory lock held");
        drop(inherited);
    }

    /// A real child that inherited the lock descriptor and is still running.
    #[test]
    fn dropping_a_lock_releases_it_while_a_child_process_holds_an_inherited_copy() {
        let (temporary, first) = trusted_root();
        let lock = first
            .lock_file("child.lock", FILE_MODE, LockKind::Exclusive)
            .expect("acquire file lock");
        let mut child = scrubbed_command("/bin/sleep", temporary.path())
            .arg(CHILD_HOLD_SECONDS)
            .stdin(std::process::Stdio::from(lock.inherited_copy()))
            .spawn()
            .expect("spawn child that inherits the lock descriptor");
        drop(lock);

        let reacquired = first.lock_file("child.lock", FILE_MODE, LockKind::Exclusive);

        child.kill().expect("stop the child");
        child.wait().expect("reap the child");
        reacquired.expect("a running child's inherited copy must not keep the lock held");
    }

    /// The decision a caller takes about `name`: its identity, mode, and content.
    fn decided(root: &TrustedDir, name: &str, mode: u32) -> (EntryIdentity, Vec<u8>) {
        let identity = root
            .entry_identity(name, EntryKind::RegularFile)
            .expect("inspect")
            .expect("exists");
        let content = root.read_file(name, mode, 1024).expect("read");
        (identity, content)
    }

    fn quarantined(root: &TrustedDir) -> Vec<String> {
        root.entry_names()
            .expect("list")
            .into_iter()
            .filter_map(|name| name.into_string().ok())
            .filter(|name| name.starts_with(".pohunek-"))
            .collect()
    }

    fn replace_exact(
        root: &TrustedDir,
        identity: EntryIdentity,
        content: &[u8],
    ) -> Result<ReplacedFile, DisplacingReplaceError> {
        root.replace_file_displacing(
            "target",
            ".target.tmp",
            b"new",
            FILE_MODE,
            DestinationExpectation::Exact {
                identity,
                mode: FILE_MODE,
                content,
            },
        )
    }

    #[test]
    fn displacing_replacement_activates_the_new_file_and_hands_back_the_original() {
        let (_temporary, root) = trusted_root();
        root.create_file("target", b"first", FILE_MODE)
            .expect("create");
        let (identity, content) = decided(&root, "target", FILE_MODE);

        let replaced =
            replace_exact(&root, identity, &content).expect("the decided file is replaced");
        assert_eq!(
            Some(replaced.written),
            root.entry_identity("target", EntryKind::RegularFile)
                .expect("inspect"),
            "the reported identity is the activated file's"
        );
        let displaced = replaced.displaced.expect("the original is displaced");

        assert_eq!(
            root.read_file("target", FILE_MODE, 16).expect("read"),
            b"new"
        );
        assert_eq!(
            quarantined(&root).len(),
            1,
            "the original waits under a quarantine name"
        );
        assert!(matches!(displaced.remove(), Ok(RemoveOutcome::Removed)));
        assert!(quarantined(&root).is_empty());

        let created = root
            .replace_file_displacing(
                "fresh",
                ".fresh.tmp",
                b"created",
                FILE_MODE,
                DestinationExpectation::Any,
            )
            .expect("an absent destination is created");
        assert!(created.displaced.is_none());
        assert!(matches!(
            root.replace_file_displacing(
                "target",
                ".target.tmp",
                b"again",
                FILE_MODE,
                DestinationExpectation::Absent,
            ),
            Err(DisplacingReplaceError::BeforeCommit(
                FsError::IdentityChanged { .. }
            ))
        ));
        assert_eq!(
            root.read_file("target", FILE_MODE, 16).expect("read"),
            b"new"
        );
    }

    #[test]
    fn displacing_replacement_refuses_every_foreign_change_after_the_decision() {
        type Foreign = fn(&TrustedDir);
        let changes: [(&str, Foreign, &[u8]); 3] = [
            (
                "in-place write to the same inode",
                |root| {
                    fs::write(root.path.join("target"), b"other").expect("write in place");
                },
                b"other",
            ),
            (
                "permission change only",
                |root| {
                    fs::set_permissions(
                        root.path.join("target"),
                        std::os::unix::fs::PermissionsExt::from_mode(0o640),
                    )
                    .expect("chmod");
                },
                b"first",
            ),
            (
                "atomic swap to another inode with the same content and mode",
                |root| {
                    fs::write(root.path.join("swap"), b"first").expect("write swap");
                    fs::set_permissions(
                        root.path.join("swap"),
                        std::os::unix::fs::PermissionsExt::from_mode(FILE_MODE),
                    )
                    .expect("chmod swap");
                    fs::rename(root.path.join("swap"), root.path.join("target")).expect("swap");
                },
                b"first",
            ),
        ];
        for (name, change, expected_content) in changes {
            let (_temporary, root) = trusted_root();
            root.create_file("target", b"first", FILE_MODE)
                .expect("create");
            let (identity, content) = decided(&root, "target", FILE_MODE);
            change(&root);
            let foreign_identity = root
                .entry_identity("target", EntryKind::RegularFile)
                .expect("inspect")
                .expect("exists");

            let refused = replace_exact(&root, identity, &content);

            assert!(
                matches!(
                    refused,
                    Err(DisplacingReplaceError::BeforeCommit(
                        FsError::IdentityChanged { .. }
                    ))
                ),
                "{name}"
            );
            assert_eq!(
                root.entry_identity("target", EntryKind::RegularFile)
                    .expect("inspect")
                    .expect("exists"),
                foreign_identity,
                "{name}: the foreign inode is back in place"
            );
            assert_eq!(
                fs::read(root.path.join("target")).expect("read"),
                expected_content,
                "{name}: the foreign change is intact"
            );
            assert!(quarantined(&root).is_empty(), "{name}: no residue");
        }
    }

    #[test]
    fn the_reported_identity_is_the_activated_file_even_if_the_path_is_swapped_after_the_rename() {
        let (_temporary, root) = trusted_root();
        root.create_file("target", b"first", FILE_MODE)
            .expect("create");
        let (identity, content) = decided(&root, "target", FILE_MODE);
        let path = root.path.join("target");
        DISPLACE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |point| {
                if point == "activated" {
                    let swap = path.with_extension("swap");
                    fs::write(&swap, b"foreign").expect("write foreign file");
                    fs::set_permissions(
                        &swap,
                        std::os::unix::fs::PermissionsExt::from_mode(FILE_MODE),
                    )
                    .expect("chmod foreign file");
                    fs::rename(&swap, &path).expect("swap the destination after activation");
                }
            }));
        });

        let outcome = replace_exact(&root, identity, &content);
        DISPLACE_HOOK.with(|hook| *hook.borrow_mut() = None);

        let Err(DisplacingReplaceError::CommittedDurabilityUncertain {
            written, displaced, ..
        }) = outcome
        else {
            panic!("a swap right after activation must be reported as uncertain");
        };
        let foreign = root
            .entry_identity("target", EntryKind::RegularFile)
            .expect("inspect")
            .expect("exists");
        assert_ne!(
            written, foreign,
            "the foreign inode is not recorded as written"
        );
        assert!(displaced.is_some(), "the original is still held");
    }

    #[test]
    fn limited_entry_listing_stops_at_the_bound_without_following_symlinks() {
        let (_temporary, root) = trusted_root();
        for index in 0..6 {
            root.create_file(format!("f{index}"), b"", FILE_MODE)
                .expect("create");
        }
        std::os::unix::fs::symlink("/", root.path.join("link")).expect("symlink");

        let (all, truncated_all) = root.entry_names_limited(100).expect("list");
        assert_eq!(all.len(), 7);
        assert!(!truncated_all);
        let (some, truncated) = root.entry_names_limited(3).expect("list");
        assert_eq!(some.len(), 3);
        assert!(truncated);
    }

    #[test]
    fn quarantine_prefix_list_covers_every_prefix_the_primitives_use() {
        let source = include_str!("filesystem.rs");
        let mut seen = 0;
        for literal in source.split('"').filter(|piece| {
            piece.starts_with(".pohunek-")
                && piece.len() > ".pohunek-".len()
                && piece.ends_with('-')
                && piece
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'-' || byte == b'.')
        }) {
            seen += 1;
            assert!(
                QUARANTINE_NAME_PREFIXES.contains(&literal),
                "{literal} is not in QUARANTINE_NAME_PREFIXES"
            );
        }
        assert!(seen >= QUARANTINE_NAME_PREFIXES.len());
    }

    /// Stages `source` and returns the staged entry.
    fn stage_source(root: &TrustedDir) -> StagedEntry {
        root.create_file("source", b"original", FILE_MODE)
            .expect("create");
        let identity = root
            .entry_identity("source", EntryKind::RegularFile)
            .expect("inspect")
            .expect("exists");
        let StageOutcome::Staged(staged) = root
            .stage("source", ".pohunek-staged-fixture", identity)
            .expect("stage")
        else {
            panic!("source must be staged");
        };
        staged
    }

    #[test]
    fn a_failed_restore_reports_where_the_entry_really_is() {
        // A failed second rename leaves the entry under the parking name.
        let (_temporary, root) = trusted_root();
        let staged = stage_source(&root);
        NEXT_MOVE_FAILURE.with(|slot| *slot.borrow_mut() = Some(io::ErrorKind::PermissionDenied));
        let error = staged
            .restore("target")
            .expect_err("the move is injected to fail");
        let location = error
            .recovery_path()
            .expect("a located failure")
            .to_path_buf();
        assert!(
            location
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with(".pohunek-restore-")),
            "{location:?}"
        );
        assert_eq!(
            fs::read(&location).expect("the entry is at the reported path"),
            b"original"
        );
        assert_ne!(location, staged.path(), "the staged name no longer exists");
        assert!(!staged.path().exists());
    }

    #[test]
    fn every_failed_restore_step_names_an_existing_location_holding_the_original() {
        for failing_sync in 0..4 {
            let (_temporary, root) = trusted_root();
            let staged = stage_source(&root);
            NEXT_SYNC_FAILURE.with(|slot| {
                *slot.borrow_mut() = Some((failing_sync, io::ErrorKind::Other));
            });

            let outcome = staged.restore("target");
            NEXT_SYNC_FAILURE.with(|slot| *slot.borrow_mut() = None);

            let Err(error) = outcome else { continue };
            let location = error
                .recovery_path()
                .map_or_else(|| staged.path(), Path::to_path_buf);
            assert_eq!(
                fs::read(&location).unwrap_or_default(),
                b"original",
                "sync #{failing_sync}: {error} points at {location:?}"
            );
        }
    }

    #[test]
    fn a_foreign_file_created_in_the_gap_is_never_overwritten() {
        let (_temporary, root) = trusted_root();
        root.create_file("target", b"first", FILE_MODE)
            .expect("create");
        let (identity, content) = decided(&root, "target", FILE_MODE);
        let path = root.path.join("target");
        DISPLACE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |point| {
                if point == "gap" {
                    fs::write(&path, b"foreign").expect("create foreign file in the gap");
                }
            }));
        });

        let refused = replace_exact(&root, identity, &content);
        DISPLACE_HOOK.with(|hook| *hook.borrow_mut() = None);

        let Err(DisplacingReplaceError::RecoveryRequired { quarantine, .. }) = refused else {
            panic!("a foreign file in the gap must require recovery");
        };
        assert_eq!(
            fs::read(root.path.join("target")).expect("read"),
            b"foreign"
        );
        assert_eq!(
            fs::read(&quarantine).expect("the original stays quarantined"),
            b"first"
        );
        assert!(
            !root.path.join(".target.tmp").exists(),
            "the temporary is discarded"
        );
    }

    #[test]
    fn an_existing_lock_probe_never_creates_the_file_and_sees_a_holder() {
        let (_temporary, root) = trusted_root();
        assert!(root
            .lock_existing_file("probe.lock", FILE_MODE, LockKind::Exclusive)
            .expect("probe a missing lock")
            .is_none());
        assert!(
            !root.path.join("probe.lock").exists(),
            "the probe must not create it"
        );

        let held = root
            .lock_file("probe.lock", FILE_MODE, LockKind::Exclusive)
            .expect("hold the lock");
        assert!(matches!(
            root.lock_existing_file("probe.lock", FILE_MODE, LockKind::Exclusive),
            Err(FsError::LockContended { .. })
        ));
        drop(held);
        let idle = root
            .lock_existing_file("probe.lock", FILE_MODE, LockKind::Exclusive)
            .expect("probe an idle lock");
        assert!(idle.is_some());
        drop(idle);
        root.lock_file("probe.lock", FILE_MODE, LockKind::Exclusive)
            .expect("the probe released the lock");
    }

    #[test]
    fn file_locks_share_or_exclude_and_ignore_the_directory_lock() {
        let (_temporary, first) = trusted_root();
        let second = TrustedDir::open_absolute(&first.path, DIRECTORY_MODE)
            .expect("open second directory descriptor");
        // An `AdvisoryLock` of the same directory does not conflict.
        let _directory_lock = first
            .acquire_lock("main.lock", FILE_MODE)
            .expect("acquire main lock");

        let shared = first
            .lock_file("side.lock", FILE_MODE, LockKind::Shared)
            .expect("first shared lock");
        let also_shared = second
            .lock_file("side.lock", FILE_MODE, LockKind::Shared)
            .expect("second shared lock");
        assert!(matches!(
            second.lock_file("side.lock", FILE_MODE, LockKind::Exclusive),
            Err(FsError::LockContended { .. })
        ));
        drop(shared);
        assert!(matches!(
            second.lock_file("side.lock", FILE_MODE, LockKind::Exclusive),
            Err(FsError::LockContended { .. })
        ));
        drop(also_shared);
        let exclusive = second
            .lock_file("side.lock", FILE_MODE, LockKind::Exclusive)
            .expect("exclusive once no shared holder remains");
        assert!(matches!(
            first.lock_file("side.lock", FILE_MODE, LockKind::Shared),
            Err(FsError::LockContended { .. })
        ));
        drop(exclusive);
        first
            .lock_file("side.lock", FILE_MODE, LockKind::Shared)
            .expect("shared after release");

        fs::set_permissions(
            first.path.join("side.lock"),
            fs::Permissions::from_mode(0o644),
        )
        .expect("widen lock file");
        assert!(matches!(
            first.lock_file("side.lock", FILE_MODE, LockKind::Shared),
            Err(FsError::UnsafeMode { .. })
        ));
    }

    #[test]
    fn atomic_replace_is_durable_and_repairs_destination_mode_drift() {
        let (temporary, trusted) = trusted_root();
        trusted
            .replace_file("record", ".record.tmp", b"first", FILE_MODE)
            .expect("install first record");
        trusted
            .replace_file("record", ".record.next", b"second", FILE_MODE)
            .expect("replace record");
        assert_eq!(
            fs::read(temporary.path().join("record")).expect("read record"),
            b"second"
        );
        assert_eq!(
            fs::metadata(temporary.path().join("record"))
                .expect("inspect record")
                .mode()
                & MODE_MASK,
            FILE_MODE
        );

        for (index, drifted_mode) in [0o600, 0o777, 0o4755].into_iter().enumerate() {
            fs::set_permissions(
                temporary.path().join("record"),
                fs::Permissions::from_mode(drifted_mode),
            )
            .expect("drift record mode");
            trusted
                .replace_file(
                    "record",
                    format!(".record.repair-{index}"),
                    b"repaired",
                    FILE_MODE,
                )
                .expect("repair record mode during replacement");
            assert_eq!(
                fs::metadata(temporary.path().join("record"))
                    .expect("inspect repaired record")
                    .mode()
                    & MODE_MASK,
                FILE_MODE
            );
        }
    }

    #[test]
    fn atomic_replace_reports_post_commit_sync_failure_without_losing_destination() {
        let (temporary, trusted) = trusted_root();
        trusted
            .replace_file("record", ".record.initial", b"old", FILE_MODE)
            .expect("install initial record");
        NEXT_SYNC_FAILURE.with(|slot| {
            // The prepared file sync succeeds; the containing-directory sync
            // immediately after the one atomic rename fails.
            *slot.borrow_mut() = Some((1, io::ErrorKind::StorageFull));
        });

        assert!(matches!(
            trusted.replace_file("record", ".record.next", b"new", FILE_MODE),
            Err(AtomicReplaceError::CommittedDurabilityUncertain(_))
        ));
        assert_eq!(
            fs::read(temporary.path().join("record")).expect("read committed record"),
            b"new"
        );
        assert!(!temporary.path().join(".record.next").exists());
    }

    #[test]
    fn a_refusing_precommit_check_leaves_the_destination_and_removes_the_temporary() {
        let (temporary, trusted) = trusted_root();
        trusted
            .replace_file("record", ".record.initial", b"old", FILE_MODE)
            .expect("install initial record");

        let refused =
            trusted.replace_file_checked("record", ".record.next", b"new", FILE_MODE, || {
                Err(FsError::IdentityChanged {
                    path: PathBuf::from("record"),
                })
            });

        assert!(matches!(
            refused,
            Err(AtomicReplaceError::BeforeCommit(
                FsError::IdentityChanged { .. }
            ))
        ));
        assert_eq!(
            fs::read(temporary.path().join("record")).expect("read record"),
            b"old"
        );
        assert!(!temporary.path().join(".record.next").exists());

        let ran = std::cell::Cell::new(false);
        trusted
            .replace_file_checked("record", ".record.next", b"new", FILE_MODE, || {
                ran.set(true);
                Ok(())
            })
            .expect("an accepting check lets the replacement commit");
        assert!(ran.get());
        assert_eq!(
            fs::read(temporary.path().join("record")).expect("read record"),
            b"new"
        );
    }

    #[test]
    fn trusted_read_is_bounded_and_rejects_symlinks() {
        let (temporary, trusted) = trusted_root();
        let record = temporary.path().join("record");
        fs::write(&record, b"bounded").expect("write record");
        fs::set_permissions(&record, fs::Permissions::from_mode(FILE_MODE))
            .expect("set record mode");
        assert_eq!(
            trusted
                .read_file("record", FILE_MODE, 7)
                .expect("read bounded record"),
            b"bounded"
        );
        assert!(matches!(
            trusted.read_file("record", FILE_MODE, 6),
            Err(FsError::FileTooLarge { max_bytes: 6, .. })
        ));
        std::os::unix::fs::symlink("record", temporary.path().join("record-link"))
            .expect("create record symlink");
        trusted
            .read_file("record-link", FILE_MODE, 7)
            .expect_err("symlink read must fail closed");
    }

    #[test]
    fn trusted_read_rejects_a_fifo_without_blocking_for_a_writer() {
        let (temporary, trusted) = trusted_root();
        let fifo = temporary.path().join("record-fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).expect("create FIFO fixture");

        assert!(matches!(
            trusted.read_file("record-fifo", FILE_MODE, 1),
            Err(FsError::UnsafeType { .. })
        ));
    }

    fn write_private(path: &Path, contents: &[u8]) {
        fs::write(path, contents).expect("write private fixture");
        fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE))
            .expect("set private fixture mode");
    }

    /// Queues an atomic replacement of `root/name`, the way store writers
    /// commit, to run when a read reaches `stage`.
    fn replace_during_read(stage: ReadStage, root: &Path, name: &str, contents: &'static [u8]) {
        let staged = root.join(format!(".{name}.next"));
        let target = root.join(name);
        READ_INTERLEAVES.with(|queue| {
            queue.borrow_mut().push_back((
                stage,
                Box::new(move || {
                    write_private(&staged, contents);
                    fs::rename(&staged, &target).expect("rename replacement over record");
                }),
            ));
        });
    }

    fn pending_read_interleaves() -> usize {
        READ_INTERLEAVES.with(|queue| queue.borrow().len())
    }

    /// Queues `action` to run when a read reaches `stage`.
    fn during_read(stage: ReadStage, action: impl FnOnce() + 'static) {
        READ_INTERLEAVES.with(|queue| queue.borrow_mut().push_back((stage, Box::new(action))));
    }

    #[test]
    fn read_returns_the_new_version_when_renamed_over_before_open() {
        let (temporary, trusted) = trusted_root();
        write_private(&temporary.path().join("record"), b"old");
        replace_during_read(ReadStage::BeforeOpen, temporary.path(), "record", b"new");

        assert_eq!(
            trusted
                .read_file("record", FILE_MODE, 3)
                .expect("the replacement is read whole"),
            b"new"
        );
        assert_eq!(pending_read_interleaves(), 0);
    }

    #[test]
    fn read_returns_the_old_version_when_renamed_over_after_open() {
        let (temporary, trusted) = trusted_root();
        write_private(&temporary.path().join("record"), b"old");
        replace_during_read(
            ReadStage::BeforeValidate,
            temporary.path(),
            "record",
            b"new",
        );

        assert_eq!(
            trusted
                .read_file("record", FILE_MODE, 3)
                .expect("the opened file stays readable through its descriptor"),
            b"old"
        );
        assert_eq!(pending_read_interleaves(), 0);
    }

    #[test]
    fn read_does_not_follow_a_symlink_renamed_over_before_open() {
        let (temporary, trusted) = trusted_root();
        let root = temporary.path().to_path_buf();
        write_private(&root.join("record"), b"old");
        write_private(&root.join("elsewhere"), b"leak");
        during_read(ReadStage::BeforeOpen, move || {
            std::os::unix::fs::symlink("elsewhere", root.join(".record.link"))
                .expect("stage symlink");
            fs::rename(root.join(".record.link"), root.join("record"))
                .expect("rename symlink over record");
        });

        let error = trusted
            .read_file("record", FILE_MODE, 4)
            .expect_err("a symlink swapped in before the open must not be followed");
        assert_eq!(
            error.raw_os_error(),
            Some(rustix::io::Errno::LOOP.raw_os_error())
        );
    }

    #[test]
    fn read_rejects_a_fifo_renamed_over_before_open_without_blocking() {
        let (temporary, trusted) = trusted_root();
        let root = temporary.path().to_path_buf();
        write_private(&root.join("record"), b"old");
        during_read(ReadStage::BeforeOpen, move || {
            nix::unistd::mkfifo(
                &root.join(".record.fifo"),
                nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
            )
            .expect("stage FIFO");
            fs::rename(root.join(".record.fifo"), root.join("record"))
                .expect("rename FIFO over record");
        });

        assert!(matches!(
            trusted.read_file("record", FILE_MODE, 3),
            Err(FsError::UnsafeType { .. })
        ));
    }

    #[test]
    fn read_rejects_a_hard_linked_file() {
        let (temporary, trusted) = trusted_root();
        write_private(&temporary.path().join("record"), b"old");
        fs::hard_link(
            temporary.path().join("record"),
            temporary.path().join("second"),
        )
        .expect("create second link");

        assert!(matches!(
            trusted.read_file("record", FILE_MODE, 3),
            Err(FsError::UnsafeLinkCount { actual: 2, .. })
        ));
    }

    #[test]
    fn open_file_returns_the_validated_inode_and_none_for_a_missing_name() {
        let (temporary, trusted) = trusted_root();
        write_private(&temporary.path().join("record"), b"contents");

        let mut file = trusted
            .open_file("record", FILE_MODE)
            .expect("open trusted file")
            .expect("existing file");
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).expect("read opened file");
        assert_eq!(contents, b"contents");
        assert_eq!(
            file.metadata().expect("inspect opened file").ino(),
            fs::symlink_metadata(temporary.path().join("record"))
                .expect("inspect record")
                .ino()
        );
        assert!(trusted
            .open_file("missing", FILE_MODE)
            .expect("missing file is not an error")
            .is_none());
        assert!(matches!(
            trusted.open_file("record", 0o700),
            Err(FsError::UnsafeMode {
                actual: FILE_MODE,
                expected: 0o700,
                ..
            })
        ));
        assert!(matches!(
            trusted.open_file("../record", FILE_MODE),
            Err(FsError::InvalidComponent { .. })
        ));
    }

    #[test]
    fn open_file_refuses_symlinks_special_files_and_hard_links() {
        let (temporary, trusted) = trusted_root();
        let root = temporary.path();
        write_private(&root.join("record"), b"contents");
        std::os::unix::fs::symlink("record", root.join("link")).expect("create symlink");
        nix::unistd::mkfifo(&root.join("fifo"), nix::sys::stat::Mode::S_IRUSR)
            .expect("create FIFO fixture");
        fs::create_dir(root.join("directory")).expect("create directory");
        write_private(&root.join("linked"), b"contents");
        fs::hard_link(root.join("linked"), root.join("second")).expect("create second link");

        for name in ["link", "fifo", "directory"] {
            assert!(
                matches!(
                    trusted.open_file(name, FILE_MODE),
                    Err(FsError::UnsafeType { .. })
                ),
                "{name} must be refused as a non-regular file"
            );
        }
        assert!(matches!(
            trusted.open_file("linked", FILE_MODE),
            Err(FsError::UnsafeLinkCount { actual: 2, .. })
        ));
    }

    #[test]
    fn open_file_refuses_a_symlink_renamed_over_before_open() {
        let (temporary, trusted) = trusted_root();
        let root = temporary.path().to_path_buf();
        write_private(&root.join("record"), b"old");
        write_private(&root.join("elsewhere"), b"leak");
        during_read(ReadStage::BeforeOpen, move || {
            std::os::unix::fs::symlink("elsewhere", root.join(".record.link"))
                .expect("stage symlink");
            fs::rename(root.join(".record.link"), root.join("record"))
                .expect("rename symlink over record");
        });

        let error = trusted
            .open_file("record", FILE_MODE)
            .expect_err("the no-follow open must refuse the symlink");
        assert_eq!(
            error.raw_os_error(),
            Some(rustix::io::Errno::LOOP.raw_os_error())
        );
        assert_eq!(pending_read_interleaves(), 0);
    }

    #[test]
    fn open_file_refuses_a_file_renamed_over_after_open() {
        let (temporary, trusted) = trusted_root();
        write_private(&temporary.path().join("record"), b"old");
        replace_during_read(
            ReadStage::BeforeValidate,
            temporary.path(),
            "record",
            b"new",
        );

        assert!(matches!(
            trusted.open_file("record", FILE_MODE),
            Err(FsError::UnsafeLinkCount { actual: 0, .. })
        ));
        assert_eq!(pending_read_interleaves(), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn open_file_rejects_a_macos_acl_granting_access_and_accepts_deny_only() {
        let temporary = pohunek_test_support::tempdir().expect("create macOS fixture root");
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture root mode");
        let trusted =
            TrustedDir::open_absolute(temporary.path(), DIRECTORY_MODE).expect("open fixture root");
        for (name, acl) in [("writable", WRITABLE_ACL), ("deny-only", DENY_ONLY_ACL)] {
            let file = temporary.path().join(name);
            write_private(&file, b"contents");
            add_acl(&file, acl);
        }

        assert!(matches!(
            trusted.open_file("writable", FILE_MODE),
            Err(FsError::UnsafeAcl { .. })
        ));
        assert!(trusted
            .open_file("deny-only", FILE_MODE)
            .expect("a deny-only ACL grants nothing")
            .is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn descriptor_acl_queries_separate_change_access_from_any_access() {
        let temporary = pohunek_test_support::tempdir().expect("create macOS fixture root");
        let cases = [
            ("none", None, false, false),
            ("deny-only", Some(DENY_ONLY_ACL), false, false),
            ("read", Some("everyone allow read"), false, true),
            ("write", Some("everyone allow write"), true, true),
            ("writable", Some(WRITABLE_ACL), true, true),
        ];
        for (name, acl, changes, access) in cases {
            let path = temporary.path().join(name);
            write_private(&path, b"contents");
            if let Some(acl) = acl {
                add_acl(&path, acl);
            }
            let file = fs::File::open(&path).expect("open ACL fixture");
            assert_eq!(
                acl_grants_change(&file).expect("query ACL"),
                changes,
                "{name}"
            );
            assert_eq!(
                acl_grants_access(&file).expect("query ACL"),
                access,
                "{name}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn inherited_macos_acl_is_rejected_from_an_owner_private_directory() {
        let temporary = pohunek_test_support::tempdir().expect("create macOS fixture root");
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture root mode");
        add_acl(temporary.path(), WRITABLE_INHERITABLE_ACL);
        let child = temporary.path().join("inherited");
        fs::create_dir(&child).expect("create ACL-inheriting child");
        fs::set_permissions(&child, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("retain private mode bits");

        assert!(matches!(
            TrustedDir::open_absolute(&child, DIRECTORY_MODE),
            Err(FsError::UnsafeAcl { .. })
        ));
        assert!(matches!(
            TrustedDir::open_absolute_owner_safe(&child, 0o022),
            Err(FsError::UnsafeAcl { .. })
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn deny_only_macos_acl_on_an_ancestor_is_accepted() {
        let temporary = pohunek_test_support::tempdir().expect("create macOS fixture root");
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture root mode");
        let ancestor = temporary.path().join("ancestor");
        let leaf = ancestor.join("leaf");
        fs::create_dir(&ancestor).expect("create ACL-bearing ancestor");
        fs::create_dir(&leaf).expect("create leaf");
        for path in [&ancestor, &leaf] {
            fs::set_permissions(path, fs::Permissions::from_mode(DIRECTORY_MODE))
                .expect("set private mode bits");
        }
        add_acl(&ancestor, DENY_ONLY_ACL);

        TrustedDir::open_absolute(&leaf, DIRECTORY_MODE)
            .expect("deny-only ancestor ACL must be accepted");
        TrustedDir::open_absolute_owner_safe(&leaf, 0o022)
            .expect("deny-only owner-safe ancestor ACL must be accepted");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn deny_only_macos_acl_on_a_final_directory_is_accepted() {
        let temporary = pohunek_test_support::tempdir().expect("create macOS fixture root");
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture root mode");
        add_acl(temporary.path(), DENY_ONLY_ACL);

        TrustedDir::open_absolute(temporary.path(), DIRECTORY_MODE)
            .expect("deny-only final ACL must be accepted");
        TrustedDir::open_absolute_owner_safe(temporary.path(), 0o022)
            .expect("deny-only owner-safe final ACL must be accepted");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acl_policy_accepts_only_deny_entries_without_acl_flags() {
        use calcifer_macos_acl::{Acl, Entry, TAG_ALLOW, TAG_DENY};

        let deny = Entry {
            tag: TAG_DENY,
            flags: 0,
            permissions: 0,
        };
        assert!(acl_is_deny_only(&Acl::default()));
        assert!(acl_is_deny_only(&Acl {
            flags: 0,
            entries: vec![deny],
        }));
        assert!(!acl_is_deny_only(&Acl {
            flags: 0,
            entries: vec![Entry {
                tag: TAG_ALLOW,
                ..deny
            }],
        }));
        assert!(!acl_is_deny_only(&Acl {
            flags: 0,
            entries: vec![Entry {
                tag: u32::MAX,
                ..deny
            }],
        }));
        assert!(!acl_is_deny_only(&Acl {
            flags: 1,
            entries: vec![deny],
        }));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn non_inherited_macos_acl_on_an_ancestor_is_rejected() {
        let temporary = pohunek_test_support::tempdir().expect("create macOS fixture root");
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture root mode");
        let ancestor = temporary.path().join("ancestor");
        let leaf = ancestor.join("leaf");
        fs::create_dir(&ancestor).expect("create ACL-bearing ancestor");
        fs::create_dir(&leaf).expect("create ACL-free leaf");
        for path in [&ancestor, &leaf] {
            fs::set_permissions(path, fs::Permissions::from_mode(DIRECTORY_MODE))
                .expect("set private mode bits");
        }
        add_acl(&ancestor, WRITABLE_ACL);

        assert!(matches!(
            TrustedDir::open_absolute(&leaf, DIRECTORY_MODE),
            Err(FsError::UnsafeAcl { path }) if path == ancestor
        ));
        assert!(matches!(
            TrustedDir::open_absolute_owner_safe(&leaf, 0o022),
            Err(FsError::UnsafeAcl { path }) if path == ancestor
        ));
    }

    #[test]
    fn move_no_replace_reports_collision_without_overwrite() {
        let (temporary, trusted) = trusted_root();
        fs::write(temporary.path().join("source"), b"source").expect("write source");
        fs::write(temporary.path().join("destination"), b"destination").expect("write destination");
        assert_eq!(
            trusted
                .move_no_replace("source", &trusted, "destination")
                .expect("attempt no-replace move"),
            MoveOutcome::DestinationExists
        );
        assert_eq!(
            fs::read(temporary.path().join("source")).expect("read source"),
            b"source"
        );
        assert_eq!(
            fs::read(temporary.path().join("destination")).expect("read destination"),
            b"destination"
        );
    }

    #[test]
    fn concurrent_no_replace_move_has_exactly_one_winner() {
        let (temporary, trusted) = trusted_root();
        for (name, bytes) in [("source-a", b"alpha"), ("source-b", b"bravo")] {
            fs::write(temporary.path().join(name), bytes).expect("write competing source");
        }
        let barrier = Arc::new(Barrier::new(2));
        let handles = ["source-a", "source-b"].map(|source| {
            let barrier = Arc::clone(&barrier);
            let root = trusted.path().to_path_buf();
            std::thread::spawn(move || {
                let directory = TrustedDir::open_absolute(&root, DIRECTORY_MODE)
                    .expect("open competing directory descriptor");
                barrier.wait();
                directory
                    .move_no_replace(source, &directory, "winner")
                    .expect("run competing no-replace move")
            })
        });
        let outcomes = handles.map(|handle| handle.join().expect("join competing move"));
        assert_eq!(
            outcomes
                .into_iter()
                .filter(|outcome| *outcome == MoveOutcome::Moved)
                .count(),
            1
        );
        let winner = fs::read(temporary.path().join("winner")).expect("read winning entry");
        assert!(winner == b"alpha" || winner == b"bravo");
        assert_eq!(
            ["source-a", "source-b"]
                .into_iter()
                .filter(|source| temporary.path().join(source).exists())
                .count(),
            1
        );
    }

    #[test]
    fn staging_sync_failure_restores_the_original_source_name() {
        let (temporary, trusted) = trusted_root();
        let source = temporary.path().join("source");
        fs::write(&source, b"source").expect("write source");
        fs::set_permissions(&source, fs::Permissions::from_mode(FILE_MODE))
            .expect("set source mode");
        let identity = trusted
            .entry_identity("source", EntryKind::RegularFile)
            .expect("inspect source")
            .expect("source exists");
        NEXT_SYNC_FAILURE.with(|slot| {
            *slot.borrow_mut() = Some((0, io::ErrorKind::StorageFull));
        });

        assert!(matches!(
            trusted.stage_random("source", ".stage-", identity),
            Err(FsError::CommittedDurabilityUncertain { .. })
        ));
        assert_eq!(fs::read(&source).expect("read restored source"), b"source");
        assert!(temporary
            .path()
            .read_dir()
            .expect("enumerate fixture")
            .all(|entry| !entry
                .expect("read fixture entry")
                .file_name()
                .to_string_lossy()
                .starts_with(".stage-")));
    }

    #[test]
    fn post_rename_staging_inspection_failure_restores_the_source() {
        let (temporary, trusted) = trusted_root();
        let source = temporary.path().join("source");
        fs::write(&source, b"source").expect("write source");
        fs::set_permissions(&source, fs::Permissions::from_mode(FILE_MODE))
            .expect("set source mode");
        let identity = trusted
            .entry_identity("source", EntryKind::RegularFile)
            .expect("inspect source")
            .expect("source exists");
        NEXT_INSPECTION_FAILURE.with(|slot| {
            // The source inspection succeeds; the first staged-name inspection fails.
            *slot.borrow_mut() = Some((1, io::ErrorKind::StorageFull));
        });

        assert!(matches!(
            trusted.stage("source", ".source.staged", identity),
            Err(FsError::Io { source, .. })
                if source.kind() == io::ErrorKind::StorageFull
        ));
        assert_eq!(fs::read(&source).expect("read restored source"), b"source");
        assert!(!temporary.path().join(".source.staged").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_case_alias_cannot_replace_an_existing_destination() {
        let (temporary, trusted) = trusted_root();
        fs::write(temporary.path().join("source ž"), b"source").expect("write Unicode source");
        fs::write(temporary.path().join("CaseTarget"), b"destination")
            .expect("write mixed-case destination");
        assert_eq!(
            trusted
                .move_no_replace("source ž", &trusted, "casetarget")
                .expect("attempt case-alias no-replace move"),
            MoveOutcome::DestinationExists,
            "native macOS CI must exercise a case-insensitive APFS volume"
        );
        assert_eq!(
            fs::read(temporary.path().join("CaseTarget")).expect("read preserved destination"),
            b"destination"
        );
    }

    #[test]
    fn staged_removal_is_bound_to_the_expected_inode() {
        let (temporary, trusted) = trusted_root();
        let source = temporary.path().join("source");
        fs::write(&source, b"source").expect("write source");
        fs::set_permissions(&source, fs::Permissions::from_mode(FILE_MODE))
            .expect("set source mode");
        let identity = trusted
            .entry_identity("source", EntryKind::RegularFile)
            .expect("inspect source")
            .expect("source exists");
        let StageOutcome::Staged(staged) = trusted
            .stage("source", ".source.staged", identity)
            .expect("stage source")
        else {
            panic!("source must be staged");
        };
        fs::remove_file(temporary.path().join(".source.staged")).expect("remove staged inode");
        fs::write(temporary.path().join(".source.staged"), b"replacement")
            .expect("write replacement");
        fs::set_permissions(
            temporary.path().join(".source.staged"),
            fs::Permissions::from_mode(FILE_MODE),
        )
        .expect("set replacement mode");
        assert_eq!(
            staged.remove().expect("protect replacement"),
            RemoveOutcome::IdentityChanged
        );
        assert_eq!(
            fs::read(temporary.path().join(".source.staged")).expect("read replacement"),
            b"replacement"
        );
    }

    #[test]
    fn staged_move_restores_its_tracked_name_after_pre_commit_failure() {
        let (source_root, source_directory) = trusted_root();
        let (destination_root, destination_directory) = trusted_root();
        let source = source_root.path().join("source");
        fs::write(&source, b"source").expect("write source");
        fs::set_permissions(&source, fs::Permissions::from_mode(FILE_MODE))
            .expect("set source mode");
        let identity = source_directory
            .entry_identity("source", EntryKind::RegularFile)
            .expect("inspect source")
            .expect("source exists");
        let StageOutcome::Staged(mut staged) = source_directory
            .stage("source", ".source.staged", identity)
            .expect("stage source")
        else {
            panic!("source must be staged");
        };
        NEXT_MOVE_FAILURE.with(|slot| {
            *slot.borrow_mut() = Some(io::ErrorKind::CrossesDevices);
        });

        assert!(matches!(
            staged.move_to(&destination_directory, "destination"),
            Err(StagedMoveError::BeforeCommit(FsError::Io { source, .. }))
                if source.kind() == io::ErrorKind::CrossesDevices
        ));
        assert_eq!(
            fs::read(staged.path()).expect("read restored staging entry"),
            b"source"
        );
        assert!(!destination_root.path().join("destination").exists());
        assert!(source_root
            .path()
            .read_dir()
            .expect("enumerate source root")
            .all(|entry| !entry
                .expect("source entry")
                .file_name()
                .to_string_lossy()
                .starts_with(".pohunek-move-")));
    }

    #[test]
    fn staged_move_tracks_recovery_rename_after_destination_collision_sync_failure() {
        let (source_root, source_directory) = trusted_root();
        let (destination_root, destination_directory) = trusted_root();
        let source = source_root.path().join("source");
        let destination = destination_root.path().join("destination");
        fs::write(&source, b"source").expect("write source");
        fs::set_permissions(&source, fs::Permissions::from_mode(FILE_MODE))
            .expect("set source mode");
        fs::write(&destination, b"destination").expect("write destination");
        fs::set_permissions(&destination, fs::Permissions::from_mode(FILE_MODE))
            .expect("set destination mode");
        let identity = source_directory
            .entry_identity("source", EntryKind::RegularFile)
            .expect("inspect source")
            .expect("source exists");
        let StageOutcome::Staged(mut staged) = source_directory
            .stage("source", ".source.staged", identity)
            .expect("stage source")
        else {
            panic!("source must be staged");
        };
        NEXT_SYNC_FAILURE.with(|slot| {
            // Quarantine synchronization succeeds; the destination collision
            // performs no sync, then the recovery rename's second sync fails.
            *slot.borrow_mut() = Some((1, io::ErrorKind::StorageFull));
        });

        assert!(matches!(
            staged.move_to(&destination_directory, "destination"),
            Err(StagedMoveError::BeforeCommit(
                FsError::CommittedDurabilityUncertain { .. }
            ))
        ));
        let staged_path = source_root
            .path()
            .canonicalize()
            .expect("canonicalize source root")
            .join(".source.staged");
        assert_eq!(staged.path(), staged_path);
        assert_eq!(
            fs::read(&staged_path).expect("read staged source"),
            b"source"
        );
        assert_eq!(
            staged.restore("source").expect("restore original source"),
            MoveOutcome::Moved
        );
        assert_eq!(fs::read(&source).expect("read restored source"), b"source");
        assert_eq!(
            fs::read(&destination).expect("read preserved destination"),
            b"destination"
        );
    }

    #[test]
    fn staged_move_reports_the_destination_after_post_commit_failure() {
        let (source_root, source_directory) = trusted_root();
        let (_destination_root, destination_directory) = trusted_root();
        let source = source_root.path().join("source");
        fs::write(&source, b"source").expect("write source");
        fs::set_permissions(&source, fs::Permissions::from_mode(FILE_MODE))
            .expect("set source mode");
        let identity = source_directory
            .entry_identity("source", EntryKind::RegularFile)
            .expect("inspect source")
            .expect("source exists");
        let StageOutcome::Staged(mut staged) = source_directory
            .stage("source", ".source.staged", identity)
            .expect("stage source")
        else {
            panic!("source must be staged");
        };
        NEXT_SYNC_FAILURE.with(|slot| {
            // Quarantine synchronization succeeds; source-directory
            // synchronization after the destination rename fails.
            *slot.borrow_mut() = Some((1, io::ErrorKind::StorageFull));
        });
        let destination = destination_directory.path().join("destination");

        assert!(matches!(
            staged.move_to(&destination_directory, "destination"),
            Err(StagedMoveError::Committed { path, .. }) if path == destination
        ));
        assert_eq!(
            fs::read(&destination).expect("read committed entry"),
            b"source"
        );
        assert!(!staged.path().exists());
    }

    #[test]
    fn hard_linked_regular_file_is_not_trusted() {
        let (temporary, trusted) = trusted_root();
        let first = temporary.path().join("first");
        fs::write(&first, b"record").expect("write first link");
        fs::hard_link(&first, temporary.path().join("second")).expect("create second link");
        assert!(matches!(
            trusted.entry_identity("first", EntryKind::RegularFile),
            Err(FsError::UnsafeLinkCount { actual: 2, .. })
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn socket_path_mode_change_is_bound_to_the_pathname_inode() {
        let (temporary, trusted) = trusted_root();
        let socket_path = temporary.path().join("control.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .expect("bind pathname Unix socket");
        let identity = trusted
            .entry_identity("control.sock", EntryKind::Socket)
            .expect("inspect socket pathname")
            .expect("socket pathname exists");
        trusted
            .set_entry_mode("control.sock", identity, FILE_MODE)
            .expect("set socket pathname mode");
        assert_eq!(
            fs::symlink_metadata(&socket_path)
                .expect("inspect socket pathname")
                .mode()
                & MODE_MASK,
            FILE_MODE
        );
    }

    #[test]
    fn hostile_regular_file_is_rejected_as_a_socket_object() {
        let (temporary, trusted) = trusted_root();
        let path = temporary.path().join("control.sock");
        fs::write(&path, b"not a socket").expect("write hostile socket object");
        fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE))
            .expect("set hostile object mode");

        assert!(matches!(
            trusted.entry_identity_with_mode("control.sock", EntryKind::Socket, FILE_MODE),
            Err(FsError::UnsafeType { .. })
        ));
        assert_eq!(
            fs::read(path).expect("hostile object preserved"),
            b"not a socket"
        );
    }

    #[test]
    fn staged_socket_bind_uses_random_names_and_exact_mode() {
        let (temporary, trusted) = trusted_root();
        let (first_name, first_listener, first_identity) = trusted
            .bind_unix_listener_staged(".socket-", FILE_MODE)
            .expect("bind first staged socket");
        let (second_name, second_listener, second_identity) = trusted
            .bind_unix_listener_staged(".socket-", FILE_MODE)
            .expect("bind second staged socket");
        assert_ne!(first_name, second_name);
        for name in [&first_name, &second_name] {
            assert_eq!(
                fs::symlink_metadata(temporary.path().join(name))
                    .expect("inspect staged socket")
                    .mode()
                    & MODE_MASK,
                FILE_MODE
            );
        }
        drop(first_listener);
        drop(second_listener);
        for (name, identity) in [(first_name, first_identity), (second_name, second_identity)] {
            let StageOutcome::Staged(staged) = trusted
                .stage_random(&name, ".socket-cleanup-", identity)
                .expect("stage socket cleanup")
            else {
                panic!("socket must remain bound to its expected inode");
            };
            assert_eq!(
                staged.remove().expect("remove staged socket"),
                RemoveOutcome::Removed
            );
        }
    }

    #[test]
    fn staged_tree_cleanup_is_descriptor_anchored_and_does_not_follow_symlinks() {
        let (temporary, trusted) = trusted_root();
        let tree = temporary.path().join("tree");
        let nested = tree.join("nested");
        let outside = temporary.path().join("outside");
        fs::create_dir(&tree).expect("create tree");
        fs::set_permissions(&tree, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set tree mode");
        fs::create_dir(&nested).expect("create nested directory");
        fs::set_permissions(&nested, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set nested mode");
        fs::write(nested.join("record"), b"managed").expect("write nested record");
        fs::set_permissions(nested.join("record"), fs::Permissions::from_mode(FILE_MODE))
            .expect("set nested record mode");
        fs::write(&outside, b"preserve").expect("write outside sentinel");
        std::os::unix::fs::symlink(&outside, tree.join("outside-link"))
            .expect("link outside sentinel");
        let identity = trusted
            .entry_identity("tree", EntryKind::Directory)
            .expect("inspect tree")
            .expect("tree exists");
        let StageOutcome::Staged(staged) = trusted
            .stage_random("tree", ".tree-cleanup-", identity)
            .expect("stage tree")
        else {
            panic!("tree must stage");
        };

        assert_eq!(
            staged.remove_tree().expect("remove staged tree"),
            RemoveOutcome::Removed
        );
        assert_eq!(
            fs::read(outside).expect("read outside sentinel"),
            b"preserve"
        );
    }

    #[test]
    fn staged_tree_cleanup_preserves_a_replacement_at_the_staging_name() {
        let (temporary, trusted) = trusted_root();
        let tree = temporary.path().join("tree");
        fs::create_dir(&tree).expect("create tree");
        fs::set_permissions(&tree, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set tree mode");
        let identity = trusted
            .entry_identity("tree", EntryKind::Directory)
            .expect("inspect tree")
            .expect("tree exists");
        let StageOutcome::Staged(staged) = trusted
            .stage_random("tree", ".tree-cleanup-", identity)
            .expect("stage tree")
        else {
            panic!("tree must stage");
        };
        let staging_path = staged.path();
        let captured = temporary.path().join("captured-tree");
        fs::rename(&staging_path, &captured).expect("move captured tree aside");
        fs::create_dir(&staging_path).expect("create replacement tree");
        fs::set_permissions(&staging_path, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set replacement mode");
        fs::write(staging_path.join("sentinel"), b"replacement")
            .expect("write replacement sentinel");

        assert_eq!(
            staged.remove_tree().expect("reject staged replacement"),
            RemoveOutcome::IdentityChanged
        );
        assert_eq!(
            fs::read(staging_path.join("sentinel")).expect("read replacement sentinel"),
            b"replacement"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "native APFS CI runs this test as root to create a foreign-owned fixture"]
    fn apfs_foreign_owned_private_directory_is_rejected() {
        assert_eq!(rustix::process::geteuid().as_raw(), 0, "test requires root");
        let temporary = pohunek_test_support::tempdir().expect("create APFS fixture");
        let canonical_path = fs::canonicalize(temporary.path()).expect("canonicalize APFS fixture");
        fs::set_permissions(&canonical_path, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set fixture mode");
        let foreign = canonical_path.join("foreign");
        fs::create_dir(&foreign).expect("create foreign directory");
        fs::set_permissions(&foreign, fs::Permissions::from_mode(DIRECTORY_MODE))
            .expect("set foreign mode");
        let status = scrubbed_command("/usr/sbin/chown", &foreign)
            .args(["1", foreign.to_str().expect("UTF-8 fixture path")])
            .status()
            .expect("run chown");
        assert!(status.success(), "chown foreign fixture");
        assert_eq!(
            fs::symlink_metadata(&foreign)
                .expect("inspect foreign fixture")
                .uid(),
            1,
            "fixture must be foreign-owned"
        );
        assert!(matches!(
            TrustedDir::open_absolute(&foreign, DIRECTORY_MODE),
            Err(FsError::UnsafeOwner {
                path,
                actual: 1,
                expected: 0
            }) if path == foreign
        ));
    }
}
