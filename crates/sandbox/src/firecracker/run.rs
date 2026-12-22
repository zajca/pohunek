//! The supervisor: starts the machine of one instance, passes the launch gate
//! and waits for the machine to end.
//!
//! Of the guest it reads the one fixed-size processor report and nothing else.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::thread;
use std::time::{Duration, Instant};

use super::{
    create_private_directory, jail_error, read_json, vmm, write_file, write_json, Instance,
    SetupRecord, INSTANCES, INSTANCE_RECORD, SETUP_RECORD,
};
use crate::artifact::{io_error, verify};
use crate::gate::judge;
use crate::jail::{Access, Bubblewrap, JailKeeper, OpenedFile};
use crate::{InstanceId, SandboxError, VsockPort};

/// How long a guest may take from the start of its machine to its processor
/// report. A guest boots in under a second; this ends one that hangs.
const GATE_DEADLINE: Duration = Duration::from_secs(30);
/// Pause between two looks for the guest's connection.
const GATE_POLL: Duration = Duration::from_millis(2);
/// Socket directory, in the instance directory.
const SOCKETS: &str = "s";
/// Name of the machine's vsock socket in the socket directory.
const VSOCK: &str = "v";

/// Runs the prepared instance `instance` of the state directory `state` until
/// its machine ends.
///
/// # Errors
///
/// Returns [`SandboxError::NotApplied`] when the guest sees the processor's
/// virtualization or reports nothing in time; the machine is then gone before
/// it mounted a disk. Returns the other [`SandboxError`]s for a host that
/// cannot run it.
pub fn run(state: &Path, instance: &InstanceId) -> Result<(), SandboxError> {
    let directory = state.join(INSTANCES).join(instance.as_str());
    let prepared: Instance = read_json(&directory.join(INSTANCE_RECORD))?;
    let record: SetupRecord = read_json(&state.join(SETUP_RECORD))?;
    let plan = &prepared.plan;
    plan.validate()?;

    let (monitor, _) = verify(&prepared.monitor, Some(&record.monitor))?;
    let (kernel, _) = verify(&plan.kernel, Some(&record.kernel))?;
    let (initrd, _) = verify(&plan.initrd, Some(&record.initrd))?;
    let read_only_disks = plan
        .read_only_disks
        .iter()
        .map(|disk| {
            let stamp = (disk.sha256 == *record.root_disk.sha256()).then_some(&record.root_disk);
            verify(disk, stamp).map(|(file, _)| file)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let session_disk = OpenedFile::open(&plan.session_disk)
        .map_err(|source| io_error(&plan.session_disk, source))?;
    let files = vmm::MachineFiles {
        kernel,
        initrd,
        read_only_disks,
        session_disk: Some(std::sync::Arc::new(session_disk)),
    };

    let sockets = directory.join(SOCKETS);
    let control = listen(&sockets)?;
    let config = directory.join("config.json");
    let template = directory.join("cpu.json");
    write_json(&config, &vmm::configuration(plan))?;
    write_file(&template, record.vendor.template().as_bytes())?;

    let unavailable = |what: String| SandboxError::Unavailable {
        what,
        remedy: "Run the sandbox setup".to_owned(),
    };
    let bubblewrap = Bubblewrap::discover().map_err(|error| unavailable(error.to_string()))?;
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
    let keeper = JailKeeper::new().map_err(|source| io_error(&directory, source))?;
    let mut machine = keeper
        .spawn(command)
        .map_err(|source| io_error(bubblewrap.path(), source))?;

    if let Err(reason) = pass_gate(&control, &mut machine) {
        // The machine may have ended on its own; either way it is reaped here.
        let _ = machine.kill();
        let _ = machine.wait();
        return Err(SandboxError::NotApplied { reason });
    }
    machine
        .wait()
        .map(drop)
        .map_err(|source| io_error(&directory, source))
}

/// Replaces the socket directory and listens for the guest's control port.
fn listen(sockets: &Path) -> Result<UnixListener, SandboxError> {
    match fs::remove_dir_all(sockets) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(io_error(sockets, error))
        }
        _ => {}
    }
    create_private_directory(sockets)?;
    // Bound through the open directory, so a long state path does not exceed
    // the length limit of a socket address.
    let directory = File::open(sockets).map_err(|source| io_error(sockets, source))?;
    let path = PathBuf::from(format!(
        "/proc/self/fd/{}/{VSOCK}_{}",
        directory.as_raw_fd(),
        VsockPort::Control.number()
    ));
    let listener = UnixListener::bind(&path).map_err(|source| io_error(sockets, source))?;
    listener
        .set_nonblocking(true)
        .map_err(|source| io_error(sockets, source))?;
    Ok(listener)
}

/// Waits for the guest's report and answers it, or says why the machine must
/// stop.
fn pass_gate(control: &UnixListener, machine: &mut Child) -> Result<(), String> {
    let deadline = Instant::now() + GATE_DEADLINE;
    let mut guest = accept(control, machine, deadline)?;
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or("the guest reported nothing in time")?;
    let failed = |error: io::Error| format!("the guest's processor report failed: {error}");
    guest.set_nonblocking(false).map_err(failed)?;
    guest.set_read_timeout(Some(remaining)).map_err(failed)?;
    judge(&mut guest).map_err(failed)?
}

fn accept(
    control: &UnixListener,
    machine: &mut Child,
    deadline: Instant,
) -> Result<UnixStream, String> {
    loop {
        match control.accept() {
            Ok((guest, _)) => return Ok(guest),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(format!("the control port failed: {error}")),
        }
        match machine.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                return Err(format!("the machine ended before its report: {status}"))
            }
            Err(error) => return Err(format!("the machine cannot be watched: {error}")),
        }
        if Instant::now() >= deadline {
            return Err("the guest reported nothing in time".to_owned());
        }
        thread::sleep(GATE_POLL);
    }
}
