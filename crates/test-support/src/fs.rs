//! File writers that never leave a write descriptor in this process, and the
//! shell-image copy that starts on every host.
//!
//! A test process starts children from several threads at once. A file written
//! in-process with [`std::fs::write`] is open for writing until the write
//! returns, and a sibling thread that spawns a process in that window gives its
//! child a copy of the descriptor until the child's own `exec`. Executing the
//! new file meanwhile fails with `ETXTBSY` ("Text file busy") on Linux and
//! macOS, and the failure disappears on the next run.
//!
//! [`write_executable`] and [`write_file`] avoid the window: a short-lived `sh`
//! child opens and fills the file and exits before the call returns, so no
//! descriptor open for writing exists in this process, or in any process it
//! forks, at any time.
//!
//! # Examples
//!
//! ```
//! use std::process::Command;
//!
//! let dir = pohunek_test_support::tempdir()?;
//! let script = dir.path().join("hello");
//! pohunek_test_support::fs::write_executable(&script, "#!/bin/sh\nexit 0\n")?;
//! assert!(Command::new(&script).status()?.success());
//! # Ok::<(), std::io::Error>(())
//! ```

// Rust guideline compliant 2026-10-02

use std::io::{Error, Result, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Shell that opens and fills the file; a POSIX `sh` exists at this path on
/// Linux and macOS.
const WRITER_SHELL: &str = "/bin/sh";

/// Script the writer shell runs: `cat` copies stdin into the file named by the
/// first positional argument, creating or truncating it.
const WRITER_SCRIPT: &str = "cat > \"$1\"";

/// Value of `$0` inside [`WRITER_SCRIPT`], shown in the shell's own error
/// messages.
const WRITER_NAME: &str = "write-file";

/// The only environment variable the writer gets: the directories `cat` is
/// looked up in. Both hold it on Linux and macOS, and nothing else from the
/// test process leaks into the writer.
const WRITER_PATH: &str = "/usr/bin:/bin";

/// Mode [`write_executable`] sets.
const EXECUTABLE_MODE: u32 = 0o755;

/// Mode a [`ModeRestoreOnDrop`] guard restores: the fixture's private
/// directory mode ([`crate::PRIVATE_DIR_MODE`]), the most restrictive
/// owner-only mode a fixture needs restored before its tree can be deleted.
const RESTORED_MODE: u32 = 0o700;

/// Restores [`RESTORED_MODE`] on `path` — and, for a directory, on every
/// directory below it — when dropped, so a fixture tree a test chmodded to
/// deny access stays deletable on every exit path, a panic included,
/// instead of only on the success path. When `path` itself is a regular
/// file, its own mode is restored; files below a guarded directory keep
/// their modes, because traversable parents are enough to list and delete
/// the tree, and widening a file's mode could make a store reject it as
/// unsafe.
///
/// The walk restores a parent before descending into it: a `0o000` parent
/// hides its children until it is readable again, and listing it needs
/// read+execute. A path that no longer exists is skipped, symlinks are
/// never followed, and a path that cannot be chmodded is left as it is:
/// the guard runs during unwinding, where a second panic would abort the
/// test process and hide the real failure.
pub struct ModeRestoreOnDrop {
    path: PathBuf,
}

impl std::fmt::Debug for ModeRestoreOnDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModeRestoreOnDrop")
            .field("path", &self.path)
            .finish()
    }
}

impl ModeRestoreOnDrop {
    /// Arms the guard for `path`, to be created right after the chmod that
    /// denies access and before any check that can panic. The mode is
    /// restored only when the guard drops.
    ///
    /// # Panics
    ///
    /// Panics when `path` does not exist, since a fixture that cannot be
    /// armed cannot be recovered from.
    #[must_use]
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        assert!(
            std::fs::symlink_metadata(&path).is_ok(),
            "mode-restore guard for {} needs an existing path",
            path.display()
        );
        Self { path }
    }

    /// Retargets the guard at `path` after `path` was renamed aside — the
    /// drop then restores the set-aside tree instead of the missing original.
    pub fn follow(&mut self, path: impl AsRef<Path>) {
        self.path = path.as_ref().to_path_buf();
    }

    /// Chmods the guarded `path` and, for a directory, every directory
    /// below it to [`RESTORED_MODE`], parent first, and ignores the first
    /// error met: during unwinding a failure here must never mask the panic
    /// that is already propagating.
    fn restore(path: &Path) {
        Self::restore_entry(path, true);
    }

    fn restore_entry(path: &Path, guarded: bool) {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return;
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return;
        }
        if !file_type.is_dir() && !guarded {
            return;
        }
        if std::fs::set_permissions(path, std::fs::Permissions::from_mode(RESTORED_MODE)).is_err() {
            return;
        }
        if !file_type.is_dir() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            Self::restore_entry(&entry.path(), false);
        }
    }
}

impl Drop for ModeRestoreOnDrop {
    fn drop(&mut self) {
        Self::restore(&self.path);
    }
}

/// Writes `content` to `path` through a child process, creating or truncating it.
///
/// This process never holds a write descriptor on the file, which avoids the
/// `ETXTBSY` race described in the [module documentation](self). The file mode
/// is whatever the process umask gives a new file; an existing file keeps its
/// mode.
///
/// # Errors
///
/// Returns an error naming `path` when the child cannot be started, when
/// writing its input fails, or when the child exits unsuccessfully (for example
/// because the parent directory does not exist), with the child's stderr in the
/// message.
///
/// # Examples
///
/// ```
/// let dir = pohunek_test_support::tempdir()?;
/// let file = dir.path().join("data");
/// pohunek_test_support::fs::write_file(&file, b"payload")?;
/// assert_eq!(std::fs::read(&file)?, b"payload");
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn write_file(path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> Result<()> {
    let path = path.as_ref();
    let failure = |detail: &dyn std::fmt::Display| {
        Error::other(format!(
            "writing {} through a child process: {detail}",
            path.display()
        ))
    };
    let mut writer = Command::new(WRITER_SHELL)
        .args(["-c", WRITER_SCRIPT, WRITER_NAME])
        .arg(path)
        .env_clear()
        .env("PATH", WRITER_PATH)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| failure(&error))?;
    let mut stdin = writer.stdin.take().expect("the writer's stdin is piped");
    // A write error means the writer already exited; its status explains why.
    let sent = stdin.write_all(content.as_ref());
    drop(stdin);
    let output = writer.wait_with_output().map_err(|error| failure(&error))?;
    if !output.status.success() {
        return Err(failure(&format_args!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    sent.map_err(|error| failure(&error))
}

/// Writes `content` to `path` as an executable file (mode `0755`).
///
/// The content is written by [`write_file`], so this process holds no write
/// descriptor on the file when it can first be executed. The mode is then set
/// with a path-based `chmod`, which opens no descriptor and does not depend on
/// the umask.
///
/// # Errors
///
/// Returns the errors of [`write_file`], and an error naming `path` when the
/// mode cannot be set.
///
/// # Examples
///
/// ```
/// use std::os::unix::fs::PermissionsExt as _;
///
/// let dir = pohunek_test_support::tempdir()?;
/// let tool = dir.path().join("tool");
/// pohunek_test_support::fs::write_executable(&tool, "#!/bin/sh\nexit 0\n")?;
/// assert_eq!(std::fs::metadata(&tool)?.permissions().mode() & 0o777, 0o755);
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn write_executable(path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> Result<()> {
    let path = path.as_ref();
    write_file(path, content)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(EXECUTABLE_MODE)).map_err(
        |error| {
            Error::new(
                error.kind(),
                format!("setting the mode of {}: {error}", path.display()),
            )
        },
    )
}

/// Copies the image of an interpreter or shell `source` to `destination`, so
/// the copy starts on every host.
///
/// The copy is made by a child `cp`, for the same reason [`write_file`] writes
/// through a child. macOS 27 kills a copy of a platform binary such as
/// `/bin/sh`, `/bin/bash` or `/usr/bin/python3` when it starts. The copy is
/// probed by running it with no arguments, and only a copy the kernel killed
/// is re-signed ad hoc, the signature every non-platform executable on macOS
/// carries; a copy that runs as copied is never modified, and no other host
/// re-signs anything. The probe checks only whether the copy starts: it
/// runs with no arguments and stdin on `/dev/null` (not closed, and with no
/// terminal), so a shell reads end-of-file at once and exits, and an
/// interpreter exits at once too, though not necessarily with success —
/// Python without a script names the missing input and exits non-zero — so
/// the probe reports only a start the kernel took by signal, and any exit
/// without a signal, whatever its code, counts as a start and is never a
/// kill.
///
/// # Errors
///
/// Returns an error naming the path when the copy or the signing fails, when
/// the copy cannot be spawned, or when it is still killed after signing.
///
/// # Examples
///
/// ```
/// use std::process::Command;
///
/// let dir = pohunek_test_support::tempdir()?;
/// let shell = dir.path().join("shell");
/// pohunek_test_support::fs::copy_shell_image("/bin/sh", &shell)?;
/// assert!(Command::new(&shell).args(["-c", "true"]).status()?.success());
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn copy_shell_image(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
    let (source, destination) = (source.as_ref(), destination.as_ref());
    run_tool(
        crate::process_env::command("cp")
            .arg("--")
            .arg(source)
            .arg(destination),
        &format!("copying {} to {}", source.display(), destination.display()),
    )?;
    #[cfg(target_os = "macos")]
    if killed_on_launch(destination)? {
        run_tool(
            crate::process_env::command("codesign")
                .args(["--force", "--sign", "-"])
                .arg(destination),
            &format!("ad-hoc signing {}", destination.display()),
        )?;
        if killed_on_launch(destination)? {
            return Err(Error::other(format!(
                "{} is killed on launch even after ad-hoc signing",
                destination.display()
            )));
        }
    }
    Ok(())
}

/// Runs `command` and fails with `what` and the child's stderr when it does
/// not exit successfully.
fn run_tool(command: &mut Command, what: &str) -> Result<()> {
    let output = command
        .output()
        .map_err(|error| Error::new(error.kind(), format!("{what}: {error}")))?;
    if output.status.success() {
        return Ok(());
    }
    Err(Error::other(format!(
        "{what} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Whether the kernel kills the image at `path` when it starts: runs it with
/// no arguments and stdin on `/dev/null`, and reports a termination by
/// signal. Only the signal matters: any exit without a signal counts as a
/// start, whatever its code — a shell on the end-of-file stdin, Python
/// naming its missing script — and was not killed.
///
/// # Errors
///
/// Returns an error when the image cannot be spawned.
#[cfg(target_os = "macos")]
fn killed_on_launch(path: &Path) -> Result<bool> {
    use std::os::unix::process::ExitStatusExt as _;

    let probe = crate::process_env::command(&path.to_string_lossy())
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| {
            Error::new(
                error.kind(),
                format!("starting {}: {error}", path.display()),
            )
        })?;
    Ok(probe.status.signal().is_some())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// Sets the flag when dropped, including while a panic unwinds, so the
    /// scoped spawn loops stop and `std::thread::scope` can return. It is
    /// created before the first sibling spawns, so a failed `Scope::spawn`
    /// also stops the siblings that already started.
    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Scripts written and started while sibling threads keep spawning
    /// processes. With `fs::write` and `set_permissions` instead of the helper,
    /// this loop fails with `ETXTBSY` in nearly every run on a Linux host
    /// (about 3 failures per 300 scripts with four siblings).
    const SCRIPT_RUNS: usize = 500;

    /// Threads that spawn processes continuously; more threads widen the window
    /// in which a fork copies a descriptor.
    const SIBLING_THREADS: usize = 4;

    /// Content larger than a pipe buffer, so the writer must drain stdin while
    /// the parent is still sending.
    const LARGE_CONTENT_BYTES: usize = 1 << 20;

    #[test]
    fn a_fresh_executable_runs_while_sibling_threads_keep_spawning() {
        let dir = crate::tempdir().expect("fixture directory");
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let _stop_siblings = StopOnDrop(&stop);
            for _ in 0..SIBLING_THREADS {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        Command::new("/bin/sh")
                            .args(["-c", "exit 0"])
                            .status()
                            .expect("sibling spawn");
                    }
                });
            }
            for run in 0..SCRIPT_RUNS {
                let path = dir.path().join(format!("fresh-{run}"));
                write_executable(&path, "#!/bin/sh\nexit 0\n").expect("write script");
                let status = Command::new(&path)
                    .status()
                    .unwrap_or_else(|error| panic!("run {run}: {error}"));
                assert!(status.success(), "run {run}: {status}");
            }
        });
    }

    #[test]
    fn executable_has_exact_content_and_mode() {
        let dir = crate::tempdir().expect("fixture directory");
        let path = dir.path().join("exact");
        let content = "#!/bin/sh\nprintf '%s' \"$1\"\n";
        write_executable(&path, content).expect("write script");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), content);
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, EXECUTABLE_MODE);
        let output = Command::new(&path).arg("ok").output().expect("run script");
        assert_eq!(output.stdout, b"ok");
    }

    #[test]
    fn file_content_is_byte_exact_for_binary_and_large_input() {
        let dir = crate::tempdir().expect("fixture directory");
        let binary = dir.path().join("binary");
        let bytes = [0_u8, 255, 10, 0, 13, 128];
        write_file(&binary, bytes).expect("write binary");
        assert_eq!(std::fs::read(&binary).expect("read"), bytes);
        let large = dir.path().join("large");
        let content = vec![b'x'; LARGE_CONTENT_BYTES];
        write_file(&large, &content).expect("write large");
        assert_eq!(std::fs::read(&large).expect("read"), content);
        write_file(&large, b"").expect("truncate");
        assert!(std::fs::read(&large).expect("read").is_empty());
    }

    #[test]
    fn mode_restore_guard_makes_a_locked_tree_readable_on_drop() {
        let dir = crate::tempdir().expect("fixture directory");
        let locked = dir.path().join("locked");
        let inner = locked.join("inner");
        std::fs::create_dir_all(&inner).expect("create locked tree");
        std::fs::write(inner.join("file"), b"").expect("write locked file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("make the tree unreadable");
        {
            let _guard = ModeRestoreOnDrop::new(&locked);
            assert_eq!(
                std::fs::metadata(&locked)
                    .expect("stat the locked directory")
                    .permissions()
                    .mode()
                    & 0o777,
                0o000,
                "the guard does not restore before drop"
            );
        };
        assert_eq!(
            std::fs::metadata(&locked)
                .expect("stat the restored directory")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "the guard restored the directory on drop"
        );
        assert!(inner.join("file").exists(), "the tree is readable again");
        std::fs::remove_dir_all(&locked).expect("the tree is deletable again");
    }

    #[test]
    fn mode_restore_guard_restores_on_panic_unwind() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let dir = crate::tempdir().expect("fixture directory");
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).expect("create locked directory");
        std::fs::write(locked.join("file"), b"").expect("write locked file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("make the directory unreadable");
        let locked_for_panic = locked.clone();
        let outcome = catch_unwind(AssertUnwindSafe(move || {
            let _guard = ModeRestoreOnDrop::new(&locked_for_panic);
            panic!("the test body fails after the chmod");
        }));
        assert!(outcome.is_err(), "the body panicked");
        assert_eq!(
            std::fs::metadata(&locked)
                .expect("stat the restored directory")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "the guard restored the mode while unwinding"
        );
        let entries: Vec<_> = std::fs::read_dir(&locked)
            .expect("the directory is readable from outside")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("file")],
            "the file inside survived below a readable directory"
        );
    }

    #[test]
    fn a_missing_directory_is_an_error_naming_the_path() {
        let dir = crate::tempdir().expect("fixture directory");
        let path = dir.path().join("missing-dir").join("file");
        let error = write_executable(&path, "x").unwrap_err();
        let message = error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(!path.exists());
    }
}
