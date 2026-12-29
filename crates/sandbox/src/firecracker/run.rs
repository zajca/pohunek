//! The supervisor: starts the machine of one instance, passes the launch gate
//! and serves its session until the machine ends.
//!
//! Of the guest it reads only the fixed-size processor report before the gate.

use crate::deadline::Deadlined;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use super::refusals;
use super::session::{self, block_signals, RawTerminal};
use super::{
    create_private_directory, jail_error, read_json, vmm, write_file, write_json, Instance,
    SetupRecord, INSTANCES, INSTANCE_RECORD, REQUESTS, SETUP_RECORD,
};
use crate::artifact::{io_error, verify};
use crate::control::{GuestUser, Program};
use crate::egress;
use crate::egress::resolver::{self, Follower};
use crate::gate::{judge, CpuReport};
use crate::jail::{Access, Bubblewrap, Jail, JailCommand, JailKeeper, OpenedFile, RunningJail};
#[cfg(feature = "roles")]
use crate::login::serve::RoleInit;
#[cfg(feature = "roles")]
use crate::login::SandboxSecret;
use crate::relay;
use crate::tools::ToolFolders;
use crate::Checkout;
use crate::{InstanceId, Plan, PlanError, SandboxError, VsockPort};
use pohunek_worker_protocol::{SandboxConfirmation, MAX_SANDBOX_CONFIRMATION_BYTES};

/// How long a guest may take from the start of its machine to its processor
/// report. A guest boots in under a second; this ends one that hangs.
const GATE_DEADLINE: Duration = Duration::from_secs(30);
/// Pause between two looks for the guest's connection.
const GATE_POLL: Duration = Duration::from_millis(2);
/// Socket directory, in the instance directory.
const SOCKETS: &str = "s";
/// Name of the machine's vsock socket in the socket directory.
const VSOCK: &str = "v";
/// Directory of the egress jail's resolver file, in the instance directory.
const RESOLVER_DIRECTORY: &str = "resolver";
/// The processor bits the guest reported, in the instance directory.
const GATE_RECORD: &str = "gate.json";

/// What the caller of the supervisor decides for one launch.
#[derive(Debug, Clone)]
pub struct Session {
    /// What the guest runs; kept in memory only.
    pub program: Program,
    /// Where the host takes the guest's hook reports. Its directory is shown to
    /// the relay.
    pub hook_socket: Option<PathBuf>,
    /// How long a stopped program has to exit.
    pub stop_grace: Duration,
    /// Socket on which the worker waits to hear whether the launch holds.
    pub confirm: Option<PathBuf>,
}

/// Runs the prepared instance `instance` of the state directory `state` until
/// its machine ends, and returns the exit status of its program.
///
/// The calling process's standard streams are the program's terminal, and it
/// takes over `SIGWINCH`, `SIGTERM`, `SIGINT` and `SIGHUP`. Call it from the
/// first thread, before any other exists.
///
/// # Errors
///
/// Returns [`SandboxError::NotApplied`] when the guest sees the processor's
/// virtualization or reports nothing in time; the machine is then gone before
/// it mounted a disk. Returns the other [`SandboxError`]s for a host that
/// cannot run it.
pub fn run(state: &Path, instance: &InstanceId, session: Session) -> Result<u8, SandboxError> {
    let mut confirm = session.confirm.clone();
    let ended = run_session(state, instance, session, &mut confirm);
    if let (Err(error), Some(socket)) = (&ended, confirm) {
        // The launch failed before it was confirmed. A worker that does not
        // hear it sees the supervisor end instead.
        let _ = tell(&socket, &refusal(error));
    }
    ended
}

/// The confirmation that says why a launch failed.
fn refusal(error: &SandboxError) -> SandboxConfirmation {
    match error {
        SandboxError::NotApplied { reason } => SandboxConfirmation::NotApplied {
            reason: reason.clone(),
        },
        SandboxError::Unavailable { what, remedy } => SandboxConfirmation::Unavailable {
            what: what.clone(),
            remedy: remedy.clone(),
        },
        SandboxError::Plan(error @ PlanError::ProgramSize(_)) => SandboxConfirmation::Unavailable {
            what: error.to_string(),
            remedy: "Start the session with a smaller environment or shorter arguments".to_owned(),
        },
        other => SandboxConfirmation::Unavailable {
            what: other.to_string(),
            remedy: "Set the sandbox up again".to_owned(),
        },
    }
}

fn tell(socket: &Path, confirmation: &SandboxConfirmation) -> io::Result<()> {
    let mut line = serde_json::to_vec(confirmation)?;
    line.truncate(MAX_SANDBOX_CONFIRMATION_BYTES - 1);
    line.push(b'\n');
    UnixStream::connect(socket)?.write_all(&line)
}

/// [`run`], which clears `confirm` once the worker was told the launch holds.
#[expect(
    clippy::too_many_lines,
    reason = "sequentially prepares, jails, gates and serves one sandbox instance"
)]
fn run_session(
    state: &Path,
    instance: &InstanceId,
    session: Session,
    confirm: &mut Option<PathBuf>,
) -> Result<u8, SandboxError> {
    let Session {
        program,
        hook_socket,
        stop_grace,
        ..
    } = session;
    program.validate()?;
    block_signals().map_err(|source| io_error(state, source))?;
    // Before the machine boots, so that nothing typed meanwhile is echoed or
    // turned into a signal.
    let _raw = RawTerminal::enter().map_err(|source| io_error(state, source))?;
    let directory = state.join(INSTANCES).join(instance.as_str());
    let prepared: Instance = read_json(&directory.join(INSTANCE_RECORD))?;
    let record: SetupRecord = read_json(&state.join(SETUP_RECORD))?;
    let guest_files =
        super::read_guest_files(&directory).map_err(|source| io_error(&directory, source))?;
    let plan = &prepared.plan;
    plan.validate()?;
    // Held until this process and every jail it starts are gone.
    let claim =
        super::instance::claim(&directory).map_err(|source| io_error(&directory, source))?;

    forget_reports(&directory)?;
    let (monitor, files) = checked_files(&prepared, &record)?;
    let sockets = directory.join(SOCKETS);
    let ports = Ports::listen(&sockets, plan)?;
    let config = directory.join("config.json");
    let template = directory.join("cpu.json");
    write_json(&config, &vmm::configuration(plan))?;
    write_file(&template, record.vendor.template().as_bytes())?;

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
    let jail = Jail {
        keep_open: Some(Arc::clone(&claim)),
        ..jail
    };
    let command = jail
        .command(&bubblewrap)
        .map_err(|error| jail_error(&error))?;
    // Prepared before the machine boots and before `confirm_launch`, so a
    // refused login leaves no machine behind; the login watcher reports an
    // unexpected proxy exit.
    let session_jails = jails(
        plan,
        &bubblewrap,
        &directory,
        &claim,
        #[cfg(feature = "roles")]
        prepare_login(plan)?,
    )?;
    let keeper = JailKeeper::new().map_err(|source| io_error(&directory, source))?;
    let mut machine = keeper
        .spawn(command)
        .map_err(|source| io_error(bubblewrap.path(), source))?;
    let mut report = None;
    let passed = pass_gate(&directory, &ports.control, &mut machine, &mut report);
    if let Err(error) = record_report(&directory, report) {
        let _ = machine.kill();
        let _ = machine.wait();
        return Err(error);
    }
    let guest = match passed {
        Ok(guest) => guest,
        Err(reason) => {
            // The machine may have ended on its own; either way it is reaped
            // here.
            let _ = machine.kill();
            let _ = machine.wait();
            return Err(SandboxError::NotApplied { reason });
        }
    };
    // Files, jail and processor are confirmed: the session may count as started.
    confirm_launch(confirm, &mut machine)?;
    // A report has a way to the host only when the plan has the port.
    let hook_socket = hook_socket.filter(|_| ports.hooks.is_some());
    let relay = relay_command(state, hook_socket.as_deref(), &bubblewrap, &claim)?;
    let export = ports
        .export
        .map(|port| export_of(port, &directory))
        .transpose()
        .map_err(|source| io_error(&directory, source))?;
    let guest = session::Guest {
        control: guest,
        export,
        egress: session_jails.egress,
        #[cfg(feature = "roles")]
        login: session_jails.login,
        hooks: ports.hooks.filter(|_| hook_socket.is_some()),
        relay,
        keeper: &keeper,
    };
    // Renews the resolver file of the session's jails for as long as it runs.
    let _resolver = session_jails.resolver;
    let connect_terminal = |machine: &mut RunningJail| {
        accept(&ports.terminal, machine, Instant::now() + GATE_DEADLINE)
    };
    session::serve(
        guest,
        connect_terminal,
        &mut machine,
        program,
        work_of(plan),
        guest_files,
        stop_grace,
    )
    .map_err(|source| io_error(&directory, source))
}

/// The error of a host that cannot run the sandbox until setup runs.
fn unavailable(what: String) -> SandboxError {
    SandboxError::Unavailable {
        what,
        remedy: "Run the sandbox setup".to_owned(),
    }
}

/// Tells the worker that the launch holds, and ends the machine when the
/// worker cannot be told.
fn confirm_launch(
    confirm: &mut Option<PathBuf>,
    machine: &mut RunningJail,
) -> Result<(), SandboxError> {
    let Some(socket) = confirm.take() else {
        return Ok(());
    };
    if let Err(source) = tell(&socket, &SandboxConfirmation::Ready) {
        let _ = machine.kill();
        let _ = machine.wait();
        return Err(io_error(&socket, source));
    }
    Ok(())
}

/// What of `plan` the guest is told with its program.
fn work_of(plan: &Plan) -> (Option<Checkout>, Option<GuestUser>, Vec<ToolFolders>) {
    let tools = plan
        .tool_disks
        .iter()
        .map(|disk| disk.mounts.clone())
        .collect();
    (plan.checkout.clone(), plan.user.clone(), tools)
}

/// What stores the guest's exports on `port` and where they are asked for.
fn export_of(port: UnixListener, directory: &Path) -> io::Result<session::Export> {
    let (waiting, published) = mpsc::channel();
    let receiver = super::export::Receiver::start(port, directory, published)?;
    Ok(session::Export {
        receiver,
        requests: listen_for_requests(directory)?,
        waiting,
    })
}

/// The guest ports a launch listens on. A port without a listener is reset,
/// so a plan without one carries nothing there.
struct Ports {
    control: UnixListener,
    terminal: UnixListener,
    hooks: Option<UnixListener>,
    export: Option<UnixListener>,
}

impl Ports {
    fn listen(sockets: &Path, plan: &Plan) -> Result<Self, SandboxError> {
        let [control, terminal] = listen(sockets, [VsockPort::Control, VsockPort::Terminal])?;
        let asked = |port: VsockPort| {
            plan.vsock
                .contains(&port)
                .then(|| listen_on(sockets, port))
                .transpose()
        };
        Ok(Self {
            control,
            terminal,
            hooks: asked(VsockPort::Hooks)?,
            export: asked(VsockPort::Git)?,
        })
    }
}

/// The jail of the relay of the instance `claim` holds, ready to start.
fn relay_command(
    state: &Path,
    hook_socket: Option<&Path>,
    bubblewrap: &Bubblewrap,
    claim: &Arc<File>,
) -> Result<JailCommand, SandboxError> {
    let supervisor = std::env::current_exe().map_err(|source| io_error(state, source))?;
    Jail {
        keep_open: Some(Arc::clone(claim)),
        ..relay::jail(&supervisor, hook_socket)?
    }
    .command(bubblewrap)
    .map_err(|error| jail_error(&error))
}

/// Removes what an earlier launch reported, so each report is of this launch or
/// absent.
fn forget_reports(directory: &Path) -> Result<(), SandboxError> {
    for report in [GATE_RECORD, refusals::RECORD] {
        match fs::remove_file(directory.join(report)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(io_error(directory, error))
            }
            _ => {}
        }
    }
    Ok(())
}

/// Opens and checks the monitor and every file of the instance's machine.
fn checked_files(
    prepared: &Instance,
    record: &SetupRecord,
) -> Result<(Arc<OpenedFile>, vmm::MachineFiles), SandboxError> {
    let plan = &prepared.plan;
    let (monitor, _) = verify(&prepared.monitor, record.stamp(&prepared.monitor))?;
    let (kernel, _) = verify(&plan.kernel, record.stamp(&plan.kernel))?;
    let (initrd, _) = verify(&plan.initrd, record.stamp(&plan.initrd))?;
    let read_only_disks = plan
        .read_only_disks
        .iter()
        .map(|disk| verify(disk, record.stamp(disk)).map(|(file, _)| file))
        .collect::<Result<Vec<_>, _>>()?;
    // Built on this host, so there is no digest to hold them against.
    let mut read_only_disks = read_only_disks;
    for disk in &plan.tool_disks {
        let opened = OpenedFile::open(&disk.path).map_err(|source| io_error(&disk.path, source))?;
        read_only_disks.push(Arc::new(opened));
    }
    let session_disk = OpenedFile::open(&plan.session_disk)
        .map_err(|source| io_error(&plan.session_disk, source))?;
    let files = vmm::MachineFiles {
        kernel,
        initrd,
        read_only_disks,
        session_disk: Some(Arc::new(session_disk)),
    };
    Ok((monitor, files))
}

/// An egress process to start with its guest port, and what renews its
/// resolver file.
type Egress = ((JailCommand, UnixListener, PathBuf), Follower);

/// The jails the session starts beside its relay, ready to start, and what
/// keeps the resolver file they read like the host's.
struct Jails {
    /// The jail, guest port and refusal record of the session's egress, when
    /// it has a network.
    egress: Option<(JailCommand, UnixListener, PathBuf)>,
    /// The jailed login proxy, when the session has a login.
    #[cfg(feature = "roles")]
    login: Option<session::PreparedLogin>,
    /// Renews the resolver file both jails read for as long as it runs.
    resolver: Option<Follower>,
}

/// The validated login configuration and initial credential of a session.
#[cfg(feature = "roles")]
type PreparedLoginData = (crate::plan::LoginUse, RoleInit, Option<SandboxSecret>);

/// Validates the login origin and configuration before the machine boots and
/// before the launch is confirmed.
#[cfg(feature = "roles")]
fn prepare_login(plan: &Plan) -> Result<Option<PreparedLoginData>, SandboxError> {
    let Some(login_use) = &plan.login else {
        return Ok(None);
    };
    let (init, secret) = super::login::init_from_file(login_use)?;
    Ok(Some((login_use.clone(), init, secret)))
}

/// Builds the jails the session starts beside its relay.
fn jails(
    plan: &Plan,
    bubblewrap: &Bubblewrap,
    directory: &Path,
    claim: &Arc<File>,
    #[cfg(feature = "roles")] prepared_login: Option<PreparedLoginData>,
) -> Result<Jails, SandboxError> {
    let (egress, resolver) = egress_of(plan, bubblewrap, directory, claim)?.unzip();
    #[cfg(feature = "roles")]
    let (login, resolver) = login_of(bubblewrap, directory, claim, resolver, prepared_login)?;
    #[cfg(not(feature = "roles"))]
    if plan.login.is_some() {
        return Err(io_error(
            directory,
            io::Error::other("login role is not compiled in"),
        ));
    }
    Ok(Jails {
        egress,
        #[cfg(feature = "roles")]
        login,
        resolver,
    })
}

/// The jail and guest port of the session's egress, when it has a network.
fn egress_of(
    plan: &Plan,
    bubblewrap: &Bubblewrap,
    directory: &Path,
    claim: &Arc<File>,
) -> Result<Option<Egress>, SandboxError> {
    let Some(policy) = &plan.network else {
        return Ok(None);
    };
    let program = std::env::current_exe().map_err(|source| io_error(directory, source))?;
    let resolved = directory.join(RESOLVER_DIRECTORY);
    create_private_directory(&resolved)?;
    let follower = resolver::follow(resolver::RESOLVER_FILE.into(), resolved.clone())
        .map_err(|source| io_error(&resolved, source))?;
    let jail = egress::jail(&program, policy, &resolved)?;
    let command = Jail {
        keep_open: Some(Arc::clone(claim)),
        ..jail
    }
    .command(bubblewrap)
    .map_err(|error| jail_error(&error))?;
    let listener = listen_on(&directory.join(SOCKETS), VsockPort::Net)?;
    let refusals = directory.join(refusals::RECORD);
    Ok(Some(((command, listener, refusals), follower)))
}

/// The login proxy ready to start with its guest port, and what renews the
/// resolver file it reads.
#[cfg(feature = "roles")]
fn login_of(
    bubblewrap: &Bubblewrap,
    directory: &Path,
    claim: &Arc<File>,
    follower: Option<Follower>,
    prepared_login: Option<PreparedLoginData>,
) -> Result<(Option<session::PreparedLogin>, Option<Follower>), SandboxError> {
    let Some((login_use, init, secret)) = prepared_login else {
        return Ok((None, follower));
    };
    let program = std::env::current_exe().map_err(|source| io_error(directory, source))?;
    let resolver = directory.join(RESOLVER_DIRECTORY);
    create_private_directory(&resolver)?;
    let follower = match follower {
        Some(follower) => follower,
        None => resolver::follow(resolver::RESOLVER_FILE.into(), resolver.clone())
            .map_err(|source| io_error(&resolver, source))?,
    };
    let jail = super::login::jail(&program, &resolver)?;
    let command = Jail {
        keep_open: Some(Arc::clone(claim)),
        ..jail
    }
    .command(bubblewrap)
    .map_err(|error| jail_error(&error))?;
    let listener = listen_on(&directory.join(SOCKETS), VsockPort::Login)?;
    Ok((
        Some(session::PreparedLogin {
            command,
            listener,
            login: login_use,
            init,
            secret,
            usage: directory.join(super::login::USAGE_RECORD),
        }),
        Some(follower),
    ))
}

/// Replaces the socket directory and listens for the guest's `ports`.
fn listen<const PORTS: usize>(
    sockets: &Path,
    ports: [VsockPort; PORTS],
) -> Result<[UnixListener; PORTS], SandboxError> {
    match fs::remove_dir_all(sockets) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(io_error(sockets, error))
        }
        _ => {}
    }
    create_private_directory(sockets)?;
    let listeners = ports
        .iter()
        .map(|&port| listen_on(sockets, port))
        .collect::<Result<Vec<_>, _>>()?;
    listeners
        .try_into()
        .map_err(|_listeners| io_error(sockets, io::Error::other("a port has no listener")))
}

/// Listens, in the instance's directory that no jail sees, for whoever asks
/// for an export of the running machine.
fn listen_for_requests(directory: &Path) -> io::Result<UnixListener> {
    let held = File::open(directory)?;
    let path = format!("/proc/self/fd/{}/{REQUESTS}", held.as_raw_fd());
    match fs::remove_file(&path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Listens for the guest's `port` in the socket directory.
pub(super) fn listen_on(sockets: &Path, port: VsockPort) -> Result<UnixListener, SandboxError> {
    let failed = |source| io_error(sockets, source);
    // Bound through the open directory, so a long state path does not exceed
    // the length limit of a socket address.
    let directory = File::open(sockets).map_err(failed)?;
    let path = PathBuf::from(format!(
        "/proc/self/fd/{}/{VSOCK}_{}",
        directory.as_raw_fd(),
        port.number()
    ));
    let listener = UnixListener::bind(&path).map_err(failed)?;
    listener.set_nonblocking(true).map_err(failed)?;
    Ok(listener)
}

/// Keeps what the guest reported, for whoever asks why a launch was let on or
/// not.
fn record_report(directory: &Path, report: Option<CpuReport>) -> Result<(), SandboxError> {
    report.map_or(Ok(()), |report| {
        let seen = serde_json::json!({
            "leaf_1_ecx": report.leaf_1_ecx,
            "leaf_8000_0001_ecx": report.leaf_8000_0001_ecx,
        });
        write_json(&directory.join(GATE_RECORD), &seen)
    })
}

/// Waits for the guest's report and answers it. Returns the control connection,
/// or why the machine must stop.
fn pass_gate(
    directory: &Path,
    control: &UnixListener,
    machine: &mut RunningJail,
    seen: &mut Option<CpuReport>,
) -> Result<UnixStream, String> {
    let deadline = Instant::now() + GATE_DEADLINE;
    let guest = accept(control, machine, deadline)?;
    // The monitor runs, and its guest has not been let on yet.
    super::processes::record(directory, machine.id())
        .map_err(|error| format!("the monitor's processes could not be recorded: {error}"))?;
    let failed = |error: io::Error| format!("the guest's processor report failed: {error}");
    judge(&mut Deadlined::new(&guest, deadline), seen).map_err(failed)??;
    // The exchange is over; the session that follows has no deadline.
    guest.set_read_timeout(None).map_err(failed)?;
    guest.set_write_timeout(None).map_err(failed)?;
    Ok(guest)
}

fn accept(
    control: &UnixListener,
    machine: &mut RunningJail,
    deadline: Instant,
) -> Result<UnixStream, String> {
    loop {
        match control.accept() {
            Ok((guest, _)) => {
                guest
                    .set_nonblocking(false)
                    .map_err(|error| format!("the guest's connection failed: {error}"))?;
                return Ok(guest);
            }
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
