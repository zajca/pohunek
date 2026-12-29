//! The probe boot: a machine with the root image and the tool disks, with no
//! network, no seed and no login, that starts every program of the tool
//! folders once and tells which of them did not start.

// Rust guideline compliant 2026-12-29

use std::fs;
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::run::listen_on;
use super::{
    create_private_directory, create_session_disk, jail_error, read_json, vmm, write_file,
    write_json, Firecracker, SetupRecord, SETUP_RECORD,
};
use crate::artifact::{io_error, verify};
use crate::control::{receive, send, GuestMessage, HostMessage};
use crate::deadline::Deadlined;
use crate::gate::judge;
use crate::jail::{Access, JailKeeper, OpenedFile, RunningJail};
use crate::probe::{ToolProbeDisk, ToolProbeFailure, MAX_PROBE_MESSAGE_BYTES, PROBE_DEADLINE};
use crate::tools::ToolDisk;
use crate::{SandboxError, VsockPort};

/// Processors of the probe machine: one is enough, the probe starts the
/// programs one after another.
const PROBE_CPUS: u8 = 1;
/// Memory in MiB of the probe machine.
const PROBE_MEMORY_MIB: u32 = 512;
/// Size in MiB of the disk the guest writes the overlay of the root image on.
/// The probe starts programs and writes nothing else.
const PROBE_DISK_MIB: u32 = 64;
/// How long the machine may take to report its processor.
const GATE_DEADLINE: Duration = Duration::from_secs(30);
/// Pause between two looks for the guest's connection.
const GATE_POLL: Duration = Duration::from_millis(2);
/// How long past [`PROBE_DEADLINE`] the host waits for the guest's answer: the
/// guest ends its probe at that bound, so the answer is written before it.
const ANSWER_MARGIN: Duration = Duration::from_secs(10);
/// Name of the probe's directory, in the state directory.
const PROBE_DIRECTORY: &str = "probe";
/// Name of the probe's socket directory, in the probe's directory.
const SOCKETS: &str = "s";

/// Removes the probe's temporary directory when dropped, including on early
/// errors and unwinding panics.
struct ProbeDirectory(PathBuf);

impl ProbeDirectory {
    fn create(state_directory: &Path) -> Result<Self, SandboxError> {
        remove_stale(state_directory);
        let path = state_directory.join(format!("{PROBE_DIRECTORY}-{}", std::process::id()));
        create_private_directory(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ProbeDirectory {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

/// Kills and reaps the probe machine when dropped, before [`ProbeDirectory`]
/// removes its disk and sockets.
struct MachineGuard(RunningJail);

impl MachineGuard {
    fn child_mut(&mut self) -> &mut RunningJail {
        &mut self.0
    }
}

impl Drop for MachineGuard {
    fn drop(&mut self) {
        let _kill = self.0.kill();
        let _wait = self.0.wait();
    }
}

/// Removes `probe-<pid>` directories left behind by processes that are no
/// longer running (for example after `SIGKILL` or `SIGTERM`).
fn remove_stale(state_directory: &Path) {
    let prefix = format!("{PROBE_DIRECTORY}-");
    let current = std::process::id();
    let Ok(entries) = fs::read_dir(state_directory) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(pid_text) = name.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(pid) = pid_text.parse::<u32>() else {
            continue;
        };
        if pid == current || is_dead(pid) {
            let _removed = fs::remove_dir_all(entry.path());
        }
    }
}

/// Whether no live process owns `pid`.
fn is_dead(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

/// Boots a machine with the root image and the tool disks, and asks the guest
/// which programs of the tool folders do not start.
///
/// The machine has no network card, no seed and no login: it reads the disks
/// and starts the programs of their folders. Only a program the loader refuses
/// is a failure.
pub(super) fn probe_tools(
    provider: &Firecracker,
    disks: &[ToolDisk],
) -> Result<Vec<ToolProbeFailure>, SandboxError> {
    // Nothing to probe needs no machine.
    if disks.is_empty() {
        return Ok(Vec::new());
    }
    let (bubblewrap, _version) = provider.check_host()?;
    let record: SetupRecord = read_json(&provider.state_directory.join(SETUP_RECORD))?;
    let images = &provider.images;
    let (monitor, _monitor_stamp) = verify(&images.monitor, record.stamp(&images.monitor))?;
    let (kernel, _kernel_stamp) = verify(&images.kernel, record.stamp(&images.kernel))?;
    let (initrd, _initrd_stamp) = verify(&images.initrd, record.stamp(&images.initrd))?;
    let (root_disk, _root_stamp) = verify(&images.root_disk, record.stamp(&images.root_disk))?;
    // The root image comes first, the tool disks follow it: the guest takes
    // them in this order.
    let mut read_only_disks = vec![root_disk];
    for disk in disks {
        // Built on this host, so there is no digest to hold them against.
        let opened = OpenedFile::open(&disk.path).map_err(|source| io_error(&disk.path, source))?;
        read_only_disks.push(Arc::new(opened));
    }
    let directory = ProbeDirectory::create(&provider.state_directory)?;
    let session = directory.path().join("session.ext4");
    create_session_disk(&session, PROBE_DISK_MIB)?;
    let session_disk = OpenedFile::open(&session).map_err(|source| io_error(&session, source))?;
    let files = vmm::MachineFiles {
        kernel,
        initrd,
        read_only_disks,
        session_disk: Some(Arc::new(session_disk)),
    };
    let sockets = directory.path().join(SOCKETS);
    create_private_directory(&sockets)?;
    let control = listen_on(&sockets, VsockPort::Control)?;
    let config = directory.path().join("config.json");
    let template = directory.path().join("cpu.json");
    write_json(
        &config,
        &vmm::probe_configuration(disks.len(), PROBE_CPUS, PROBE_MEMORY_MIB),
    )?;
    write_file(&template, record.vendor.template().as_bytes())?;
    let jail = vmm::jail(
        &monitor,
        &files,
        vec![
            (&config, vmm::CONFIG, Access::ReadOnly),
            (&template, vmm::TEMPLATE, Access::ReadOnly),
            vmm::sockets(&sockets),
        ],
        &["--no-api", "--config-file", vmm::CONFIG],
    );
    let command = jail
        .command(&bubblewrap)
        .map_err(|error| jail_error(&error))?;
    let keeper = JailKeeper::new().map_err(|source| io_error(directory.path(), source))?;
    let mut machine = MachineGuard(
        keeper
            .spawn(command)
            .map_err(|source| io_error(bubblewrap.path(), source))?,
    );
    // `machine` drops before `directory`, killing and reaping the VM before
    // its disk and sockets are removed.
    ask(machine.child_mut(), &control, disks, directory.path())
}

/// Lets the guest through the gate and asks it what does not start.
fn ask(
    machine: &mut RunningJail,
    control: &UnixListener,
    disks: &[ToolDisk],
    directory: &Path,
) -> Result<Vec<ToolProbeFailure>, SandboxError> {
    let failed = |source: io::Error| io_error(directory, source);
    let deadline = Instant::now() + GATE_DEADLINE;
    let mut guest = accept(control, machine, deadline, directory)?;
    let mut seen = None;
    let verdict = judge(&mut Deadlined::new(&guest, deadline), &mut seen).map_err(failed)?;
    if let Err(reason) = verdict {
        return Err(SandboxError::NotApplied { reason });
    }
    // The guest bounds every program it starts and the probe as a whole; the
    // host waits a little past that bound, so a guest that stopped answering
    // fails the probe instead of holding the host forever.
    let waited = PROBE_DEADLINE.saturating_add(ANSWER_MARGIN);
    guest.set_read_timeout(Some(waited)).map_err(failed)?;
    guest.set_write_timeout(Some(waited)).map_err(failed)?;
    let asked = HostMessage::ProbeTools {
        disks: probe_disks(disks),
    };
    send(&mut guest, &asked, MAX_PROBE_MESSAGE_BYTES).map_err(failed)?;
    let message: GuestMessage = receive(&mut guest, MAX_PROBE_MESSAGE_BYTES).map_err(failed)?;
    match message {
        GuestMessage::ToolsProbed { failed } => Ok(failed),
        GuestMessage::Failed { reason } => Err(SandboxError::Unavailable {
            what: reason,
            remedy: "Run the sandbox setup again".to_owned(),
        }),
        GuestMessage::Exited { .. } => Err(SandboxError::Unavailable {
            what: "the guest did not answer the probe".to_owned(),
            remedy: "Run the sandbox setup again".to_owned(),
        }),
    }
}

/// Waits for the guest's connection to the control port.
fn accept(
    control: &UnixListener,
    machine: &mut RunningJail,
    deadline: Instant,
    directory: &Path,
) -> Result<UnixStream, SandboxError> {
    let failed = |source: io::Error| io_error(directory, source);
    loop {
        match control.accept() {
            Ok((guest, _)) => {
                guest.set_nonblocking(false).map_err(failed)?;
                return Ok(guest);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(failed(error)),
        }
        match machine.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                return Err(SandboxError::NotApplied {
                    reason: format!("the machine ended before its report: {status}"),
                })
            }
            Err(error) => return Err(failed(error)),
        }
        if Instant::now() >= deadline {
            return Err(SandboxError::NotApplied {
                reason: "the guest reported nothing in time".to_owned(),
            });
        }
        thread::sleep(GATE_POLL);
    }
}

/// The disks the guest probes, each named by its image.
fn probe_disks(disks: &[ToolDisk]) -> Vec<ToolProbeDisk> {
    disks
        .iter()
        .map(|disk| ToolProbeDisk {
            tool: name_of(&disk.path),
            folders: disk.mounts.clone(),
        })
        .collect()
}

/// The name of an image, which is the name of its file.
fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::process::Command;

    use super::*;

    #[test]
    fn probe_directory_is_removed_on_drop_and_unwind() {
        let state = pohunek_test_support::tempdir().expect("state directory");
        let path = {
            let guard = ProbeDirectory::create(state.path()).expect("create probe directory");
            let path = guard.path().to_path_buf();
            fs::write(path.join("session.ext4"), b"data").expect("write session placeholder");
            assert!(path.is_dir());
            path
        };
        assert!(!path.exists(), "drop removed {}", path.display());

        let state_for_panic = state.path().to_path_buf();
        let path_slot = std::sync::Mutex::new(None);
        let slot_ref = &path_slot;
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let guard = ProbeDirectory::create(&state_for_panic).expect("create probe directory");
            fs::write(guard.path().join("config.json"), b"{}").expect("write config placeholder");
            *slot_ref.lock().expect("lock path slot") = Some(guard.path().to_path_buf());
            panic!("simulated early failure during probe");
        }));
        assert!(outcome.is_err());
        let unwound = path_slot.into_inner().expect("path slot").expect("path");
        assert!(!unwound.exists(), "unwind removed {}", unwound.display());
    }

    #[test]
    fn stale_probe_directory_of_dead_process_is_removed_and_live_is_kept() {
        let state = pohunek_test_support::tempdir().expect("state directory");
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn short-lived child");
        let dead_pid = child.id();
        let _status = child.wait().expect("reap child");

        let abandoned = state.path().join(format!("{PROBE_DIRECTORY}-{dead_pid}"));
        fs::create_dir(&abandoned).expect("create abandoned probe dir");
        fs::write(abandoned.join("session.ext4"), b"stale").expect("write stale file");

        let live = state
            .path()
            .join(format!("{PROBE_DIRECTORY}-{}", std::process::id()));
        // A directory owned by another live process must stay untouched.
        let parent_pid = nix::unistd::getppid().as_raw();
        let other_live = state.path().join(format!("{PROBE_DIRECTORY}-{parent_pid}"));
        fs::create_dir(&other_live).expect("create other live probe dir");

        let unrelated = state.path().join("instances");
        fs::create_dir(&unrelated).expect("create unrelated dir");

        let guard = ProbeDirectory::create(state.path()).expect("create current probe directory");
        assert_eq!(guard.path(), live);
        assert!(
            !abandoned.exists(),
            "stale dir {} was removed",
            abandoned.display()
        );
        assert!(
            other_live.is_dir(),
            "live dir {} was kept",
            other_live.display()
        );
        assert!(unrelated.is_dir(), "unrelated dir was kept");
        drop(guard);
        assert!(!live.exists(), "current probe dir was removed on drop");
    }

    #[test]
    fn stale_symlink_is_not_removed_or_followed() {
        let state = pohunek_test_support::tempdir().expect("state directory");
        let target = pohunek_test_support::tempdir().expect("target directory");
        let marker = target.path().join("keep");
        fs::write(&marker, b"ok").expect("write marker");

        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn short-lived child");
        let dead_pid = child.id();
        let _status = child.wait().expect("reap child");

        let link = state.path().join(format!("{PROBE_DIRECTORY}-{dead_pid}"));
        std::os::unix::fs::symlink(target.path(), &link).expect("create symlink");

        let _guard = ProbeDirectory::create(state.path()).expect("create probe directory");
        assert!(link.is_symlink(), "symlink was left untouched");
        assert!(marker.is_file(), "symlink target was untouched");
    }
}
