//! Fixture roots for tests that build trusted directories or Unix sockets.
//!
//! Pohunek's trusted filesystem layer refuses to traverse a symlinked path
//! component, and a Unix socket path must fit the platform's `sun_path`
//! (104 bytes on Darwin, 108 on Linux, both including the terminating NUL).
//! The standard temporary directory violates both on macOS: it is a per-user
//! directory under `/var/folders/...`, where `/var` is a symlink to
//! `/private/var`, and the prefix alone takes about 50 bytes. Tests that put
//! a trusted root or a socket under a fixture directory therefore take that
//! directory from this crate instead of from [`std::env::temp_dir`].
//!
//! [`temp_root`] names the base directory; [`tempdir`] and [`tempdir_with_prefix`]
//! create a private, uniquely named directory under it that is removed when
//! the returned guard drops.
//!
//! It also resolves the runtime artifacts tests depend on: [`manifest_dir`],
//! [`workspace_root`], [`bin_exe`] and [`worker_binary`] read the test
//! process's environment or its own executable location when called, never
//! a path baked in at compile time. A nextest archive extracted at a different
//! absolute path therefore finds its binaries and source files; [`bin_exe`]
//! falls back to the binary beside the test profile and to the workspace build
//! directory, so a test may run a binary of another crate.
//!
//! The [`mod@env`] module holds [`env::TestEnv`], the per-test fixture that owns a
//! private root, working directory, `HOME` and XDG directories, and builds a
//! scrubbed environment for child processes.
//!
//! The [`wait`] module holds the readiness waits: [`wait::HANG_GUARD`], the
//! single ceiling every incidental-deadline wait is bounded by, and
//! [`wait::poll_until`], [`wait::wait_until`] and [`wait::guard`], which fail
//! with a message naming the awaited condition instead of hanging until nextest
//! terminates the test.
//!
//! The [`process_env`] module holds [`process_env::ProcessEnv`], the one
//! binary-wide lock and unwind-safe override for tests that must change the
//! process environment in-process.
//!
//! The [`git`] module holds [`git::command`], the `git` a test runs: no global
//! or system Git configuration, a `HOME` no account owns, a fixed identity and
//! no prompt, so a developer's signing, hook or URL-rewrite settings cannot
//! reach a fixture repository. [`git::command_with_inherited_environment`] is
//! for a scenario whose subject is how `git` reacts to settings it sets itself.
//!
//! The [`time`] module holds [`time::AutoAdvanceInhibitor`] and
//! [`time::TIMER_TICK`], which let a test on tokio's paused clock await real
//! I/O without the clock racing ahead of it.
//!
//! The [`mod@fs`] module holds [`fs::write_executable`], [`fs::write_file`] and
//! [`fs::ModeRestoreOnDrop`]: the writers write fixture files through a child
//! process so that no write descriptor in this process can make a later `exec`
//! fail with `ETXTBSY`, and the guard restores a fixture tree's mode on drop,
//! so a test that chmodded it to deny access leaves it deletable on every
//! exit path, a panic included.
//!
//! The [`bind_redirect`] module (Linux), holds the `LD_PRELOAD` shim that moves a
//! daemon's overlay-range listener to loopback and records the original target.
//!
//! The `catalog` module, compiled with the `catalog` feature, holds a
//! throwaway signing key, trust anchor and signed runtime catalog for tests
//! that install an official package.
//!
//! The [`hold`] module holds the process image fixtures start when they need a
//! long-lived process whose ownership markers the kernel always exposes, which
//! a restricted platform binary on macOS 27 is not.
//!
//! The [`host_lock`] module holds [`host_lock::HostLock`], an exclusive lock
//! shared by every test run of the current user on the host, for tests that a
//! nextest group cannot keep apart because they run in separate runs.
//!
//! The [`spawned_daemon`] module holds the environment switch and helpers that
//! make a spawned test daemon observe the host through the test-host process
//! view, so another test's unreadable fixture process cannot decide its session
//! removal.
//!
//! The [`workers`] module holds [`workers::WorkerGuard`], which terminates the
//! `pohunek-sessiond` workers a fixture root owns when it drops and fails the
//! test that left them running; [`env::TestEnv`] carries one for its root.
//!
//! The [`owner`] module holds [`owner::OwnerReaper`], which arms the
//! `pohunek-test-reaper` helper for the root, so the processes of the root are
//! swept when the test process dies without unwinding; [`env::TestEnv`] carries
//! one for its root. [`reaper_binary`] resolves the helper beside the test
//! profile like [`worker_binary`].
//!
//! This crate is a development dependency only; production code never picks
//! its paths from here.
//!
//! # Examples
//!
//! ```
//! let fixture = pohunek_test_support::tempdir()?;
//! assert!(fixture.path().starts_with(pohunek_test_support::temp_root()));
//! # Ok::<(), std::io::Error>(())
//! ```

// Rust guideline compliant 2026-10-14

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
pub mod bind_redirect;
#[cfg(feature = "catalog")]
pub mod catalog;
pub mod env;
pub mod fs;
pub mod git;
pub mod hold;
pub mod host_lock;
pub mod owner;
pub mod process_env;
pub mod spawned_daemon;
pub mod time;
pub mod wait;
pub mod workers;

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// Resolved, short system temporary directory on macOS.
///
/// `/tmp` is a symlink to this directory on macOS. pohunek's own macOS
/// runtime default (`/private/tmp/pohunek-<uid>`) uses the same base, so
/// fixtures under it face the same trusted-filesystem checks as production.
#[cfg(target_os = "macos")]
const MACOS_TEMP_ROOT: &str = "/private/tmp";

/// Name prefix of the directories [`tempdir`] creates.
///
/// Kept short because every byte of a fixture root counts against the
/// `sun_path` limit of the sockets tests bind beneath it.
const DEFAULT_PREFIX: &str = "ph-";

/// Environment variable Cargo sets to the package directory of the running test.
const MANIFEST_DIR_VAR: &str = "CARGO_MANIFEST_DIR";

/// Prefix of the per-binary variables Cargo sets for integration tests.
const BIN_EXE_PREFIX: &str = "CARGO_BIN_EXE_";

/// Environment variable that points tests at an explicit session worker binary.
const WORKER_OVERRIDE_VAR: &str = "POHUNEK_WORKER_BIN";

/// Environment variable that overrides the fixture base directory.
///
/// When set and non-empty, [`temp_root`] uses this value as the raw base on
/// all platforms instead of the platform default. It is still canonicalized
/// through `resolve_root` to ensure it exists and contains no symlinks. The
/// macOS archive smoke sets this to point fixtures at a short root it owns, so
/// its sandbox can confine unix sockets to that root instead of the global
/// `/private/tmp/(ph-|pohunek-)` regex.
const TEMP_ROOT_OVERRIDE_VAR: &str = "POHUNEK_TEST_TEMP_ROOT";

/// File name of the CLI binary inside the Cargo profile directory.
const CLI_FILE_NAME: &str = "pohunek";

/// File name of the daemon binary inside the Cargo profile directory.
const DAEMON_FILE_NAME: &str = "pohunekd";

/// File name of the session worker inside the Cargo profile directory.
const WORKER_FILE_NAME: &str = "pohunek-sessiond";

/// Name of the directory Cargo places test binaries in, below the profile directory.
const DEPS_DIR_NAME: &str = "deps";

/// Command that builds the session worker, quoted in the missing-worker panic.
const WORKER_BUILD_HINT: &str = "cargo build -p pohunek-session-worker --bin pohunek-sessiond";

/// Environment variable that points tests at an explicit reaper binary.
const REAPER_OVERRIDE_VAR: &str = "POHUNEK_REAPER_BIN";

/// File name of the test-owner reaper inside the Cargo profile directory.
const REAPER_FILE_NAME: &str = "pohunek-test-reaper";

/// Command that builds the test-owner reaper, quoted in the missing-reaper error.
const REAPER_BUILD_HINT: &str = "cargo build -p pohunek-test-support --bin pohunek-test-reaper";

/// Variables through which the environment names a workspace binary, keyed by
/// the binary's file name.
///
/// These are the repository-wide overrides: CI exports them and the daemon and
/// CLI integration tests read them directly. The affected guard keeps the first
/// three as its `BINARY_VARIABLES` (`crates/xtask/src/affected/guard.rs`), so a
/// renamed variable must change both tables. A binary without an entry derives
/// its variable from the file name instead.
const BINARY_OVERRIDE_VARS: &[(&str, &str)] = &[
    (CLI_FILE_NAME, "POHUNEK_CLI_BIN"),
    (DAEMON_FILE_NAME, "POHUNEK_DAEMON_BIN"),
    (WORKER_FILE_NAME, WORKER_OVERRIDE_VAR),
    (REAPER_FILE_NAME, REAPER_OVERRIDE_VAR),
];

/// Command that builds every workspace binary, quoted in the missing-binary panic.
const BIN_BUILD_HINT: &str = "cargo build --workspace --bins";

/// Mode of every fixture directory.
///
/// The trusted filesystem layer rejects group- or world-accessible private
/// roots, so fixtures start owner-only like production state directories.
pub(crate) const PRIVATE_DIR_MODE: u32 = 0o700;

/// Sets `path` to [`PRIVATE_DIR_MODE`] exactly.
///
/// The mode passed when a directory is created is filtered by the process
/// umask, which only removes bits: a mask such as `0o077` leaves `0o700`, but
/// one that clears owner bits leaves a directory its owner cannot enter. An
/// explicit `chmod` after creation makes the mode independent of the umask.
pub(crate) fn make_private(path: &Path) -> std::io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))
}

/// Resolves `raw` to an absolute path without symlinked components.
///
/// A relative `raw` is taken relative to the directory `cwd` returns; an
/// absolute one is canonicalized directly and `cwd` is never called, so an
/// unreadable working directory only matters when it is needed. Taking the
/// working directory as a provider keeps callers and tests independent of
/// process-global state.
///
/// # Errors
///
/// Returns the I/O error when `cwd` fails for a relative `raw`, or when the
/// resolved path does not exist or cannot be canonicalized.
fn resolve_root(
    raw: &Path,
    cwd: impl FnOnce() -> std::io::Result<PathBuf>,
) -> std::io::Result<PathBuf> {
    if raw.is_absolute() {
        std::fs::canonicalize(raw)
    } else {
        std::fs::canonicalize(cwd()?.join(raw))
    }
}

/// Returns the base directory test fixtures create their roots under.
///
/// The result is always absolute and free of symlinked components. When
/// `POHUNEK_TEST_TEMP_ROOT` is set and non-empty, it is used as the raw base
/// on all platforms. Otherwise, on macOS the base is `/private/tmp`, short
/// enough for socket paths nested several levels below it. On other platforms
/// it is [`std::env::temp_dir`]. A relative `TMPDIR` or override is resolved
/// against the working directory and a symlinked one is replaced by its target.
///
/// # Panics
///
/// Panics when the base directory does not exist or cannot be resolved, or when
/// it is relative and the working directory cannot be determined, since no
/// fixture can be created beneath it.
#[must_use]
pub fn temp_root() -> PathBuf {
    let raw = std::env::var_os(TEMP_ROOT_OVERRIDE_VAR)
        .filter(|value| !value.is_empty())
        .map_or_else(default_temp_root, PathBuf::from);
    resolve_root(&raw, std::env::current_dir).unwrap_or_else(|error| {
        panic!(
            "temporary root {} cannot be resolved to a canonical path: {error}",
            raw.display()
        )
    })
}

/// Returns the default temporary root path for macOS: `/private/tmp`.
#[cfg(target_os = "macos")]
fn default_temp_root() -> PathBuf {
    PathBuf::from(MACOS_TEMP_ROOT)
}

/// Returns the default temporary root path for non-macOS platforms: [`std::env::temp_dir`].
#[cfg(not(target_os = "macos"))]
fn default_temp_root() -> PathBuf {
    std::env::temp_dir()
}

/// Creates a private fixture directory under [`temp_root`].
///
/// This is the drop-in replacement for [`tempfile::tempdir`]. The directory is
/// owner-only (`0700`, whatever the process umask) and is removed with its contents when the returned
/// guard drops.
///
/// # Errors
///
/// Returns the I/O error when the directory cannot be created.
pub fn tempdir() -> std::io::Result<tempfile::TempDir> {
    tempdir_with_prefix(DEFAULT_PREFIX)
}

/// Creates a private fixture directory under [`temp_root`] named `prefix` plus
/// a random suffix.
///
/// Use a short `prefix`: it counts against the socket path limit of anything
/// bound beneath the directory.
///
/// # Errors
///
/// Returns the I/O error when the directory cannot be created.
pub fn tempdir_with_prefix(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    private_tempdir(tempfile::Builder::new().prefix(prefix))
}

std::thread_local! {
    /// Directories of the current test thread, removed when it ends.
    static THREAD_TEMP_DIRS: std::cell::RefCell<Vec<tempfile::TempDir>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Creates a private directory that lives until the calling thread ends.
///
/// For fixture helpers that return a bare path and are called from many tests.
/// The test harness runs every test on a thread of its own, so the end of that
/// thread is the end of the test.
///
/// # Panics
///
/// Panics when [`tempdir_with_prefix`] cannot create the directory, since a
/// fixture that cannot be created cannot be recovered from.
#[must_use]
pub fn thread_scoped_tempdir(prefix: &str) -> PathBuf {
    let guard = tempdir_with_prefix(prefix).expect("create the thread-scoped temporary directory");
    let path = guard.path().to_path_buf();
    THREAD_TEMP_DIRS.with(|dirs| dirs.borrow_mut().push(guard));
    path
}

/// Creates a private fixture directory under [`temp_root`] whose name is
/// `random_bytes` random characters and nothing else.
///
/// For a caller whose socket budget leaves no room for a prefix or the
/// default six random characters.
///
/// # Errors
///
/// Returns the I/O error when the directory cannot be created.
pub fn tempdir_with_random_bytes(random_bytes: usize) -> std::io::Result<tempfile::TempDir> {
    private_tempdir(tempfile::Builder::new().prefix("").rand_bytes(random_bytes))
}

/// Creates the directory `builder` names under [`temp_root`], owner-only.
fn private_tempdir(builder: &mut tempfile::Builder<'_, '_>) -> std::io::Result<tempfile::TempDir> {
    // The mode requested at creation keeps the directory owner-only from the
    // first instant; the explicit chmod makes it exactly 0700 under any umask.
    let dir = builder
        .permissions(std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))
        .tempdir_in(temp_root())?;
    make_private(dir.path())?;
    Ok(dir)
}

/// Returns the value of a required variable or a message naming it.
fn require_var(name: &str, value: Option<OsString>) -> Result<OsString, String> {
    value.ok_or_else(|| format!("environment variable {name} is not set; run the test through `cargo test` or `cargo nextest run`"))
}

/// Derives the workspace root from a package directory of the `crates/<name>` layout.
fn workspace_root_of(manifest_dir: &Path) -> Option<PathBuf> {
    manifest_dir.parent()?.parent().map(Path::to_path_buf)
}

/// Derives the Cargo profile directory from the path of a test executable.
///
/// Test binaries live at `<profile>/deps/<name>-<hash>`, where `<profile>` is
/// `target/debug` or `target/<triple>/debug`.
fn profile_dir_of(exe: &Path) -> Result<PathBuf, String> {
    let deps = exe
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == DEPS_DIR_NAME));
    deps.and_then(Path::parent).map(Path::to_path_buf).ok_or_else(|| {
        format!(
            "test executable {} is not in a `{DEPS_DIR_NAME}` directory of a Cargo profile; set {WORKER_OVERRIDE_VAR} to the worker binary",
            exe.display()
        )
    })
}

/// Resolves the worker path: the override when present (unchanged), else the
/// worker file inside the profile directory of `exe`.
fn resolve_worker(override_path: Option<OsString>, exe: &Path) -> Result<PathBuf, String> {
    match override_path {
        Some(path) => Ok(PathBuf::from(path)),
        None => profile_dir_of(exe).map(|dir| dir.join(WORKER_FILE_NAME)),
    }
}

/// Returns the package directory of the crate whose test is running.
///
/// Reads `CARGO_MANIFEST_DIR` from the process environment when called, so the
/// result follows an extracted nextest archive instead of the build location.
///
/// # Panics
///
/// Panics when `CARGO_MANIFEST_DIR` is not set, which means the test was not
/// started through Cargo or nextest.
///
/// # Examples
///
/// ```
/// assert!(pohunek_test_support::manifest_dir().join("Cargo.toml").is_file());
/// ```
#[must_use]
pub fn manifest_dir() -> PathBuf {
    match require_var(MANIFEST_DIR_VAR, std::env::var_os(MANIFEST_DIR_VAR)) {
        Ok(dir) => PathBuf::from(dir),
        Err(message) => panic!("{message}"),
    }
}

/// Returns the workspace root, two levels above the package directory.
///
/// Relies on the `crates/<name>` layout of this workspace.
///
/// # Panics
///
/// Panics when [`manifest_dir`] panics, or when the derived directory holds no
/// `Cargo.toml`.
///
/// # Examples
///
/// ```
/// assert!(pohunek_test_support::workspace_root().join("Cargo.toml").is_file());
/// ```
#[must_use]
pub fn workspace_root() -> PathBuf {
    let manifest = manifest_dir();
    let root = workspace_root_of(&manifest).unwrap_or_else(|| {
        panic!(
            "package directory {} has no workspace root two levels up",
            manifest.display()
        )
    });
    assert!(
        root.join("Cargo.toml").is_file(),
        "{} is not a workspace root (no Cargo.toml); expected the crates/<name> layout",
        root.display()
    );
    root
}

/// Returns the path of a workspace binary a test runs.
///
/// Every step is read when called, so an extracted nextest archive or a
/// relocated checkout follows. `name` is the file name of the binary, as it
/// is built and installed (`pohunek`, `pohunekd`, `pohunek-sessiond`).
///
/// 1. `POHUNEK_<NAME>_BIN`, the override, is returned unchanged. The
///    repository's names are `POHUNEK_CLI_BIN` (`pohunek`),
///    `POHUNEK_DAEMON_BIN` (`pohunekd`), `POHUNEK_WORKER_BIN`
///    (`pohunek-sessiond`) and `POHUNEK_REAPER_BIN` (`pohunek-test-reaper`); a
///    binary without one derives `POHUNEK_<NAME>_BIN`, with the file name in
///    upper case and every other character replaced by `_`.
/// 2. `CARGO_BIN_EXE_<name>`, which Cargo sets for a test of the binary's own
///    package, with `name` spelled as in the `[[bin]]` target.
/// 3. The binary beside the Cargo profile directory of the running test
///    executable, where `cargo build`, `scripts/affected` and a nextest archive
///    place it.
/// 4. The binary in the workspace build directory, which covers a test
///    executable outside a profile `deps` directory, such as a doctest.
///
/// # Panics
///
/// Panics naming the override variable, every path tried and the build command
/// when no step locates the binary.
#[must_use]
pub fn bin_exe(name: &str) -> PathBuf {
    match resolve_bin_exe(
        name,
        std::env::var_os(bin_override_var(name)),
        std::env::var_os(format!("{BIN_EXE_PREFIX}{name}")),
        std::env::current_exe().ok().as_deref(),
        workspace_build_dir_holding(name),
    ) {
        Ok(path) => path,
        Err(message) => panic!("{message}"),
    }
}

/// Returns the override variable of the binary `name`.
///
/// A binary named in [`BINARY_OVERRIDE_VARS`] reads the variable registered
/// there. Any other name is upper-cased with every other character replaced by
/// `_`, so a new binary has an override without a table entry.
fn bin_override_var(name: &str) -> String {
    if let Some((_, variable)) = BINARY_OVERRIDE_VARS
        .iter()
        .find(|(file_name, _)| *file_name == name)
    {
        return (*variable).to_owned();
    }
    let upper: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("POHUNEK_{upper}_BIN")
}

/// Resolves a workspace binary from values a caller read, so tests can drive
/// every step without touching the process environment.
///
/// `build_dir` is the workspace build directory [`bin_exe`] derived for the
/// same `name`.
fn resolve_bin_exe(
    name: &str,
    override_path: Option<OsString>,
    cargo_path: Option<OsString>,
    exe: Option<&Path>,
    build_dir: Option<PathBuf>,
) -> Result<PathBuf, String> {
    if let Some(path) = override_path {
        return Ok(PathBuf::from(path));
    }
    if let Some(path) = cargo_path {
        return Ok(PathBuf::from(path));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(beside) = exe.and_then(|exe| profile_dir_of(exe).ok()) {
        candidates.push(beside.join(name));
    }
    if let Some(build) = build_dir {
        let path = build.join(name);
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    }
    if let Some(found) = candidates.iter().find(|path| path.is_file()) {
        return Ok(found.clone());
    }
    let tried = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "binary {name} does not exist; set {} to it or build it with `{BIN_BUILD_HINT}` (tried {tried})",
        bin_override_var(name)
    ))
}

/// Returns the libtest arguments that select exactly one test of this binary.
///
/// For a test that re-runs its own test executable to select test `leaf`
/// of the module the caller is in: pass `module_path!()` as `module_path`.
/// libtest names a test by its path below the crate root, so the first segment
/// of `module_path` (the test crate itself) is dropped. The result is right
/// both when a test file is its own test binary and when it is a module of a
/// larger one; a bare `--exact <leaf>` matches nothing in the second case.
///
/// # Examples
///
/// ```
/// let filter = pohunek_test_support::exact_test_filter("all::service_lock", "probe");
/// assert_eq!(filter, ["--exact", "service_lock::probe"]);
/// let filter = pohunek_test_support::exact_test_filter("service_lock", "probe");
/// assert_eq!(filter, ["--exact", "probe"]);
/// ```
#[must_use]
pub fn exact_test_filter(module_path: &str, leaf: &str) -> [String; 2] {
    let name = match module_path.split_once("::") {
        Some((_crate_root, modules)) => format!("{modules}::{leaf}"),
        None => leaf.to_owned(),
    };
    ["--exact".to_owned(), name]
}

/// Returns the path of the `pohunek-sessiond` session worker binary.
///
/// `POHUNEK_WORKER_BIN`, when set, is returned unchanged. Otherwise the worker
/// is expected beside the test's Cargo profile directory, derived from the
/// running test executable, so it works in an extracted nextest archive.
///
/// # Panics
///
/// Panics when the test executable is not under a profile `deps` directory, or
/// when the derived path is not a file; the message names
/// `cargo build -p pohunek-session-worker --bin pohunek-sessiond`.
#[must_use]
pub fn worker_binary() -> PathBuf {
    let override_path = std::env::var_os(WORKER_OVERRIDE_VAR);
    let overridden = override_path.is_some();
    let exe = std::env::current_exe()
        .unwrap_or_else(|error| panic!("cannot determine the test executable path: {error}"));
    let path = resolve_worker(override_path, &exe).unwrap_or_else(|message| panic!("{message}"));
    assert!(
        overridden || path.is_file(),
        "session worker {} does not exist; build it with `{WORKER_BUILD_HINT}`",
        path.display()
    );
    path
}

/// Returns the path of the `pohunek-test-reaper` helper binary, resolved in
/// order: `POHUNEK_REAPER_BIN` when set; else the binary beside the test's
/// Cargo profile directory, so it works in an extracted nextest archive; else
/// the binary beside the test executable itself, which is how the release
/// consumer artifact ships it next to a copied test binary; else the workspace
/// build directory, which covers doctest executables that are not under a
/// profile `deps` directory.
///
/// # Panics
///
/// Panics when no lookup locates the binary or the resolved path is not a file;
/// the message names `cargo build -p pohunek-test-support --bin pohunek-test-reaper`.
#[must_use]
pub fn reaper_binary() -> PathBuf {
    try_reaper_binary().unwrap_or_else(|error| panic!("{error}"))
}

/// [`reaper_binary`] as an I/O error, so [`owner::OwnerReaper::arm`] can fail
/// the fixture instead of panicking.
///
/// # Errors
///
/// Returns a [`std::io::ErrorKind::NotFound`] error naming the build command
/// when the reaper binary is missing.
pub(crate) fn try_reaper_binary() -> std::io::Result<PathBuf> {
    let path = if let Some(path) = std::env::var_os(REAPER_OVERRIDE_VAR) {
        PathBuf::from(path)
    } else {
        let exe = std::env::current_exe().map_err(|error| {
            std::io::Error::other(format!(
                "cannot determine the test executable path: {error}"
            ))
        })?;
        if let Ok(profile) = profile_dir_of(&exe) {
            profile.join(REAPER_FILE_NAME)
        } else {
            // An executable copied beside the helper (the release consumer
            // artifact ships both) resolves it next to itself; a doctest
            // executable is not under a profile `deps` directory, so resolve
            // the helper in the workspace build instead.
            let beside = exe.with_file_name(REAPER_FILE_NAME);
            if beside.is_file() {
                beside
            } else {
                workspace_build_dir()
                    .ok_or_else(|| {
                        std::io::Error::other(format!(
                            "cannot locate a Cargo profile directory of {}; set {REAPER_OVERRIDE_VAR} to the reaper binary",
                            exe.display()
                        ))
                    })?
                    .join(REAPER_FILE_NAME)
            }
        }
    };
    if !path.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "test-owner reaper {} does not exist; build it with `{REAPER_BUILD_HINT}`",
                path.display()
            ),
        ));
    }
    Ok(path)
}

/// Returns the build directory of the workspace that holds the reaper binary,
/// for a caller whose executable is not a Cargo target, such as a doctest.
fn workspace_build_dir() -> Option<PathBuf> {
    workspace_build_dir_holding(REAPER_FILE_NAME)
}

/// Returns the build directory of the workspace that holds `file_name`.
///
/// A doctest executable is not under a profile `deps` directory, so a binary it
/// runs is resolved in the workspace build directory instead. `debug` comes
/// before `release`; when neither holds the file, `debug` is returned so the
/// caller names the path it expected.
fn workspace_build_dir_holding(file_name: &str) -> Option<PathBuf> {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let manifest = PathBuf::from(std::env::var_os(MANIFEST_DIR_VAR)?);
            workspace_root_of(&manifest).map(|root| root.join("target"))
        })?;
    for profile in ["debug", "release"] {
        let dir = target.join(profile);
        if dir.join(file_name).is_file() {
            return Some(dir);
        }
    }
    Some(target.join("debug"))
}

#[cfg(test)]
crate::hold_image!();

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    use super::{
        profile_dir_of, resolve_bin_exe, resolve_root, resolve_worker, temp_root, tempdir,
    };

    #[test]
    fn override_is_returned_unchanged_without_a_file_check() {
        let path = resolve_worker(
            Some(OsString::from("/nonexistent/relative/../worker")),
            Path::new("/irrelevant/not-in-deps"),
        );
        assert_eq!(path, Ok(PathBuf::from("/nonexistent/relative/../worker")));
    }

    #[test]
    fn profile_dir_comes_from_a_host_build() {
        let exe = Path::new("/x/target/debug/deps/state_authority-0123abcd");
        assert_eq!(profile_dir_of(exe), Ok(PathBuf::from("/x/target/debug")));
        assert_eq!(
            resolve_worker(None, exe),
            Ok(PathBuf::from("/x/target/debug/pohunek-sessiond"))
        );
    }

    #[test]
    fn profile_dir_comes_from_a_cross_build() {
        let exe = Path::new("/x/target/aarch64-apple-darwin/debug/deps/cli-0123abcd");
        assert_eq!(
            profile_dir_of(exe),
            Ok(PathBuf::from("/x/target/aarch64-apple-darwin/debug"))
        );
    }

    #[test]
    fn executable_outside_deps_is_an_error_naming_the_override() {
        let error = profile_dir_of(Path::new("/x/target/debug/cli")).unwrap_err();
        assert!(error.contains("POHUNEK_WORKER_BIN"), "{error}");
        resolve_worker(None, Path::new("/x/target/debug/cli")).unwrap_err();
    }

    #[test]
    fn bin_override_variable_is_the_registered_one_or_derived_from_the_name() {
        assert_eq!(super::bin_override_var("pohunek"), "POHUNEK_CLI_BIN");
        assert_eq!(super::bin_override_var("pohunekd"), "POHUNEK_DAEMON_BIN");
        assert_eq!(
            super::bin_override_var("pohunek-sessiond"),
            "POHUNEK_WORKER_BIN"
        );
        assert_eq!(
            super::bin_override_var("pohunek-test-reaper"),
            "POHUNEK_REAPER_BIN"
        );
        assert_eq!(
            super::bin_override_var("some-future-binary"),
            "POHUNEK_SOME_FUTURE_BINARY_BIN"
        );
    }

    #[test]
    fn bin_override_is_returned_unchanged_without_a_file_check() {
        let resolved = resolve_bin_exe(
            "pohunekd",
            Some(OsString::from("/nonexistent/relative/../pohunekd")),
            Some(OsString::from("/ignored/cargo/pohunekd")),
            None,
            None,
        );
        assert_eq!(
            resolved,
            Ok(PathBuf::from("/nonexistent/relative/../pohunekd"))
        );
    }

    #[test]
    fn bin_of_the_test_package_wins_over_every_file_beside_it() {
        let fixture = tempdir().expect("create fixture");
        let profile = fixture.path().join("debug");
        std::fs::create_dir_all(profile.join("deps")).expect("create deps");
        let exe = profile.join("deps/cli-0123abcd");
        std::fs::write(profile.join("pohunekd"), "beside").expect("write beside");
        let resolved = resolve_bin_exe(
            "pohunekd",
            None,
            Some(OsString::from("/cargo/pohunekd")),
            Some(&exe),
            Some(fixture.path().join("build")),
        );
        assert_eq!(resolved, Ok(PathBuf::from("/cargo/pohunekd")));
    }

    #[test]
    fn bin_resolves_beside_the_profile_directory_of_a_foreign_test() {
        let fixture = tempdir().expect("create fixture");
        let profile = fixture.path().join("debug");
        std::fs::create_dir_all(profile.join("deps")).expect("create deps");
        let exe = profile.join("deps/cli-0123abcd");
        let expected = profile.join("pohunekd");
        std::fs::write(&expected, "binary").expect("write binary");
        let resolved = resolve_bin_exe(
            "pohunekd",
            None,
            None,
            Some(&exe),
            Some(fixture.path().join("build")),
        );
        assert_eq!(resolved, Ok(expected));
    }

    #[test]
    fn bin_resolves_in_the_workspace_build_directory_for_a_doctest() {
        let fixture = tempdir().expect("create fixture");
        let exe = fixture.path().join("doctest-0123abcd");
        std::fs::write(&exe, "test executable").expect("write executable");
        let build = fixture.path().join("target/debug");
        std::fs::create_dir_all(&build).expect("create build directory");
        let expected = build.join("pohunekd");
        std::fs::write(&expected, "binary").expect("write binary");
        let resolved = resolve_bin_exe("pohunekd", None, None, Some(&exe), Some(build));
        assert_eq!(resolved, Ok(expected));
    }

    #[test]
    fn a_missing_binary_names_the_override_the_attempts_and_the_build_command() {
        let error = resolve_bin_exe("pohunekd", None, None, None, None).unwrap_err();
        assert!(error.contains("POHUNEK_DAEMON_BIN"), "{error}");
        assert!(error.contains("cargo build --workspace --bins"), "{error}");
        assert!(error.contains("pohunekd"), "{error}");
    }

    #[test]
    fn workspace_root_holds_the_workspace_manifest() {
        let root = super::workspace_root();
        assert!(root.join("Cargo.toml").is_file(), "{}", root.display());
        assert!(root.join("crates/test-support").is_dir());
    }

    /// Darwin's `sun_path` capacity, including the terminating NUL.
    #[cfg(target_os = "macos")]
    const DARWIN_SUN_PATH_CAPACITY: usize = 104;

    /// Longest suffix the daemon tests append below a fixture root for a
    /// socket, e.g. `/runtime/pohunek/workers/<session-id>/control.sock`.
    #[cfg(target_os = "macos")]
    const NESTED_SOCKET_SUFFIX: usize = 64;

    #[test]
    fn temp_root_has_no_symlinked_component() {
        let root = temp_root();
        let canonical = std::fs::canonicalize(&root).expect("canonicalize temp root");
        assert_eq!(root, canonical);
    }

    /// Working-directory provider that fails the test when it is consulted.
    fn never_called_cwd() -> std::io::Result<PathBuf> {
        panic!("the working directory must not be read for an absolute root")
    }

    #[test]
    fn resolve_root_makes_a_relative_root_absolute_and_canonical() {
        let fixture = tempdir().expect("create fixture");
        let base = std::fs::canonicalize(fixture.path()).expect("canonicalize fixture");
        std::fs::create_dir_all(base.join("a/b")).expect("create nested directory");
        let resolved = resolve_root(Path::new("b/../b"), || Ok(base.join("a"))).expect("resolve");
        assert!(resolved.is_absolute(), "{}", resolved.display());
        assert_eq!(resolved, base.join("a/b"));
    }

    #[test]
    fn resolve_root_follows_a_symlinked_root_to_the_real_path() {
        let fixture = tempdir().expect("create fixture");
        let base = std::fs::canonicalize(fixture.path()).expect("canonicalize fixture");
        let real = base.join("real");
        std::fs::create_dir(&real).expect("create real directory");
        std::os::unix::fs::symlink(&real, base.join("link")).expect("create symlink");
        let resolved =
            resolve_root(&base.join("link"), never_called_cwd).expect("resolve absolute link");
        assert_eq!(resolved, real);
        let relative =
            resolve_root(Path::new("link"), || Ok(base.clone())).expect("resolve relative link");
        assert_eq!(relative, real);
    }

    #[test]
    fn resolve_root_resolves_an_absolute_root_when_the_cwd_is_unreadable() {
        let fixture = tempdir().expect("create fixture");
        let base = std::fs::canonicalize(fixture.path()).expect("canonicalize fixture");
        let resolved = resolve_root(&base, never_called_cwd).expect("resolve");
        assert_eq!(resolved, base);
    }

    #[test]
    fn resolve_root_propagates_a_cwd_failure_for_a_relative_root() {
        let error = resolve_root(Path::new("relative"), || {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn resolve_root_reports_a_missing_root() {
        let fixture = tempdir().expect("create fixture");
        let error =
            resolve_root(Path::new("missing"), || Ok(fixture.path().to_path_buf())).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn fixture_is_private_and_removed_on_drop() {
        let fixture = tempdir().expect("create fixture");
        let path = fixture.path().to_path_buf();
        assert!(path.starts_with(temp_root()));
        let mode = std::fs::metadata(&path)
            .expect("stat fixture")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, super::PRIVATE_DIR_MODE);
        drop(fixture);
        assert!(!path.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_fixture_leaves_room_for_nested_sockets() {
        let fixture = tempdir().expect("create fixture");
        let length = fixture.path().as_os_str().len();
        assert!(
            length + NESTED_SOCKET_SUFFIX < DARWIN_SUN_PATH_CAPACITY,
            "{length}"
        );
    }

    /// Prefix of the lines the umask probe child prints.
    const UMASK_PROBE_LINE: &str = "umask-probe:";

    /// Umask that removes every permission bit, the worst case for `mkdir`.
    const OWNER_MASKING_UMASK: &str = "777";

    /// Re-executes this test binary for `probe` under an owner-masking umask and
    /// returns the probe's `umask-probe:` lines.
    ///
    /// The umask is process-global, so it is set in a child: POSIX `sh` has the
    /// `umask` builtin and exists at `/bin/sh` on Linux and macOS.
    fn run_probe_under_masking_umask(probe: &str) -> Vec<String> {
        let exe = std::env::current_exe().expect("test executable");
        let output = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                &format!("umask {OWNER_MASKING_UMASK}; exec \"$0\" \"$@\""),
            ])
            .arg(exe)
            .args(["--ignored", "--exact", probe, "--nocapture"])
            .output()
            .expect("run probe child");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "probe {probe} failed: {stderr}");
        String::from_utf8(output.stdout)
            .expect("utf-8 stdout")
            .lines()
            .filter_map(|line| line.strip_prefix(UMASK_PROBE_LINE))
            .map(str::to_owned)
            .collect()
    }

    /// Child half of [`fixture_is_private_under_an_owner_masking_umask`].
    #[test]
    #[ignore = "child process of fixture_is_private_under_an_owner_masking_umask"]
    fn umask_probe_tempdir() {
        let fixture = tempdir().expect("create fixture under the masking umask");
        std::fs::write(fixture.path().join("file"), b"x").expect("write into the fixture");
        let mode = std::fs::metadata(fixture.path())
            .expect("stat fixture")
            .permissions()
            .mode();
        println!("{UMASK_PROBE_LINE}{:o}", mode & 0o777);
    }

    #[test]
    fn fixture_is_private_under_an_owner_masking_umask() {
        let lines = run_probe_under_masking_umask("tests::umask_probe_tempdir");
        assert_eq!(lines, [format!("{:o}", super::PRIVATE_DIR_MODE)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linked_holding_image_holds_under_the_name_of_its_link() {
        use std::os::unix::process::ExitStatusExt as _;

        /// Name of the thread libtest runs the holding test on, cut to the 15
        /// bytes of a thread name.
        const HOLD_THREAD: &str = "hold_image::hol";

        /// Ends the holder when the scenario fails before it kills it.
        struct Holder(std::process::Child);
        impl Drop for Holder {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let dir = tempdir().expect("fixture directory");
        let link = dir.path().join("codex");
        crate::hold::link_as(&link).expect("name the holding image");
        let mut holder = Holder(
            crate::hold::command_for(&link)
                .spawn()
                .expect("start the holder"),
        );
        let pid = holder.0.id();
        // `spawn` returns before the child has execed, and until `execve` replaces
        // it `/proc/<pid>/comm` carries the name of the thread that spawned the
        // child, so the name is read only once the holding test proves the image
        // has started. The holding test runs on its own thread once the image has
        // started libtest; an image that exited instead (a multicall binary
        // rejecting the name, a binary without the declaration) never gets one.
        let comm = crate::wait::poll_until("the holder runs the holding test", || {
            let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
            let holds = tasks
                .filter_map(Result::ok)
                .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
                .any(|name| name.trim() == HOLD_THREAD);
            if !holds {
                return None;
            }
            std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()
        });
        holder.0.kill().expect("kill the holder");
        let status = holder.0.wait().expect("reap the holder");

        assert_eq!(comm.trim(), "codex");
        assert_eq!(
            status.signal(),
            Some(9),
            "the holder ended by itself: {status}"
        );
    }
}
