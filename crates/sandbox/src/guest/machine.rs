//! Running inside the machine.

use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::fs::{fchown, lchown};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use nix::mount::{mount, MsFlags};
use nix::sys::reboot::{reboot, RebootMode};
use nix::sys::signal::{kill, killpg, Signal};
use nix::sys::socket::{connect, socket, AddressFamily, SockFlag, SockType, VsockAddr};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{setsid, Pid};
use pohunek_sandbox::control::{
    receive, send, GuestMessage, GuestUser, HostMessage, Program, Size, MAX_GUEST_MESSAGE_BYTES,
    MAX_HOST_MESSAGE_BYTES,
};
use pohunek_sandbox::gate::{report, Answer, CpuReport};
use pohunek_sandbox::import::EXPORT_DEADLINE;
use pohunek_sandbox::probe::{ToolProbeDisk, MAX_PROBE_MESSAGE_BYTES};
use pohunek_sandbox::relay::MAX_HOOK_BYTES;
use pohunek_sandbox::tools::ToolFolders;
use pohunek_sandbox::{Checkout, VsockPort};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcsetwinsize, Winsize};

/// Context id of the host.
const HOST_CID: u32 = 2;
/// Environment variable of the program that names its hook socket.
const HOOK_SOCKET_VARIABLE: &str = "POHUNEK_WORKER_SOCKET_PATH";
/// Argument with which the helper runs itself to become the program.
const BECOME_PROGRAM: &str = "--become-program";
/// The role that carries the work out of the guest.
const EXPORT: &str = "--export";
/// The first virtio disk is the root image; the last one is the session disk.
const ROOT_DISK: &str = "/dev/vda";
/// The second virtio disk of a machine with a checkout is its seed.
const SEED_DISK: &str = "/dev/vdb";
/// Where the seed is mounted.
const SEED_PATH: &str = "/run/seed";
/// Git of the root image, and where it finds its own programs.
pub(crate) const GIT: &str = "/usr/bin/git";
pub(crate) const GUEST_PATH: &str = "/usr/bin:/bin";
/// Letters of the virtio disks in the order the host attaches them.
const DISK_LETTERS: &str = "abcdefghij";
/// Pause between two looks for the program's end.
const WAIT_POLL: Duration = Duration::from_millis(10);
/// How long the processes a program left behind have to end before the final
/// export. It comes out of the margin the host allows on top of the program's
/// grace and the export's deadline.
const END_GRACE: Duration = Duration::from_secs(2);
/// Longest the program's end waits for the session disk to become read-only.
/// It comes out of the same margin as [`END_GRACE`].
const SEAL_DEADLINE: Duration = Duration::from_secs(1);
/// How long the rest of the terminal output may take after the program ended.
/// A process the program left behind keeps the terminal open for ever.
const DRAIN_DEADLINE: Duration = Duration::from_secs(1);
/// Copy buffer of the terminal.
const TERMINAL_BUFFER_BYTES: usize = 16 * 1024;

pub(crate) fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    if std::env::args_os()
        .nth(1)
        .is_some_and(|first| first == EXPORT)
    {
        return crate::export::run(std::env::args_os().skip(2));
    }
    if arguments
        .next()
        .is_some_and(|first| first == BECOME_PROGRAM)
    {
        // Returns only when the program could not be started.
        let error = become_program(arguments);
        let _ = writeln!(io::stderr(), "pohunek: cannot run the program: {error}");
        return ExitCode::from(127);
    }
    if let Err(error) = run() {
        // The kernel log is the only place left when the host cannot be told.
        let _ = writeln!(io::stderr(), "pohunek-sandbox-guest: {error}");
    }
    // Ends the machine: the kernel command line turns a restart into an exit of
    // the monitor.
    nix::unistd::sync();
    let _ = reboot(RebootMode::RB_AUTOBOOT);
    ExitCode::FAILURE
}

/// Makes the session disk read-only, which writes its journal out: after an
/// orderly stop its image is complete as it is. A disk that stays writable is
/// only synced, and its next mount replays the journal.
fn seal_session_disk() {
    let (done, sealed) = mpsc::channel();
    thread::spawn(move || {
        let flags = MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
        let _ = done.send(mount(
            None::<&str>,
            crate::memory::INSIDE,
            None::<&str>,
            flags,
            None::<&str>,
        ));
    });
    match sealed.recv_timeout(SEAL_DEADLINE) {
        Ok(Ok(())) => {}
        failed => {
            let _ = writeln!(
                io::stderr(),
                "pohunek-sandbox-guest: the session disk stays writable: {failed:?}"
            );
        }
    }
}

fn run() -> io::Result<()> {
    early_mounts()?;
    let mut control = dial(VsockPort::Control)?;
    if report(&mut control, CpuReport::of_this_processor())? != Answer::Go {
        return Ok(());
    }
    let started = receive(&mut control, MAX_HOST_MESSAGE_BYTES)?;
    match started {
        HostMessage::ProbeTools { disks } => probe(&mut control, &disks),
        HostMessage::Start {
            program,
            size,
            network,
            login,
            checkout,
            user,
            tools,
            files,
        } => {
            let outcome = serve(
                &mut control,
                &program,
                size,
                Ports { network, login },
                checkout.as_ref(),
                user.as_ref(),
                &tools,
                &files,
            );
            if let (Ok(_), Some(checkout)) = (&outcome, &checkout) {
                // What the program left running would write on past the export, and
                // the host would take the export for all there is.
                end_other_processes();
                // On the disk first: an export that overruns loses no write.
                nix::unistd::sync();
                export(checkout);
            }
            let message = match outcome {
                Ok((status, output_bytes)) => GuestMessage::Exited {
                    status,
                    output_bytes,
                },
                Err(error) => GuestMessage::Failed {
                    reason: error.to_string(),
                },
            };
            // Synced before the host learns of the end, so it may stop the machine.
            nix::unistd::sync();
            seal_session_disk();
            send(&mut control, &message, MAX_GUEST_MESSAGE_BYTES)?;
            // The host closes once it has read the message.
            let mut rest = [0];
            let _ = control.read(&mut rest);
            Ok(())
        }
        _ => Err(io::Error::other("the host sent no program to run")),
    }
}

/// Mounts the tool disks and tells the host which programs of their folders do
/// not start.
///
/// The machine has no seed and no login: it reads the disks and starts the
/// programs of their folders with `--version`.
fn probe(control: &mut File, disks: &[ToolProbeDisk]) -> io::Result<()> {
    let folders: Vec<ToolFolders> = disks.iter().map(|disk| disk.folders.clone()).collect();
    // The root image comes first, the tool disks follow it.
    enter_root(false, !folders.is_empty())?;
    crate::tools::mount_tools(&folders, 1, None)?;
    let message = match pohunek_sandbox::probe::probe_folders(disks) {
        Ok(failed) => GuestMessage::ToolsProbed { failed },
        Err(incomplete) => GuestMessage::Failed {
            reason: incomplete.to_string(),
        },
    };
    send(control, &message, MAX_PROBE_MESSAGE_BYTES)?;
    // The host closes once it has read the message.
    let mut rest = [0];
    let _ = control.read(&mut rest);
    Ok(())
}

/// Runs the final export of `checkout` and ends it at its deadline. What it
/// could not send is missing on the host, which says so.
fn export(checkout: &Checkout) {
    let Ok(mut export) = start_export(checkout, "final", 0) else {
        return;
    };
    let deadline = Instant::now() + EXPORT_DEADLINE;
    while matches!(export.try_wait(), Ok(None)) {
        if Instant::now() >= deadline {
            kill_export(export.id());
            let _ = export.wait();
            break;
        }
        thread::sleep(WAIT_POLL);
    }
}

fn kill_export(process: u32) {
    // Gone already is what this asks for.
    if let Ok(group) = i32::try_from(process).map(Pid::from_raw) {
        let _ = killpg(group, Signal::SIGKILL);
    }
}

/// Starts the export of `checkout` as a program of its own.
fn start_export(checkout: &Checkout, kind: &str, request: u32) -> io::Result<std::process::Child> {
    let extra = checkout
        .extra_ref
        .as_ref()
        .map_or("-", |extra| extra.commit.as_str());
    Command::new("/proc/self/exe")
        .args([
            EXPORT,
            &checkout.path,
            &checkout.commit,
            extra,
            &checkout.author_name,
            &checkout.author_email,
            &checkout.started.to_string(),
            kind,
            &request.to_string(),
        ])
        .env_clear()
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
}

fn mounted(
    source: &str,
    target: &str,
    kind: &str,
    flags: MsFlags,
    options: Option<&str>,
) -> io::Result<()> {
    fs::create_dir_all(target)?;
    mount(Some(source), target, Some(kind), flags, options)
        .map_err(|errno| io::Error::other(format!("mount {source} on {target}: {errno}")))
}

fn early_mounts() -> io::Result<()> {
    mounted("proc", "/proc", "proc", MsFlags::empty(), None)?;
    mounted("sysfs", "/sys", "sysfs", MsFlags::empty(), None)?;
    mounted("devtmpfs", "/dev", "devtmpfs", MsFlags::MS_NOSUID, None)
}

/// Puts the writable overlay of the session disk on the root image and makes it
/// this process's root, with the seed disk mounted when there is a checkout.
fn enter_root(seeded: bool, tools: bool) -> io::Result<()> {
    let session_disk = DISK_LETTERS
        .chars()
        .map(|letter| format!("/dev/vd{letter}"))
        .take_while(|disk| Path::new(disk).exists())
        .last()
        .filter(|disk| disk != ROOT_DISK)
        .ok_or_else(|| io::Error::other("the machine has no session disk"))?;
    mounted(
        ROOT_DISK,
        "/lower",
        "ext4",
        MsFlags::MS_RDONLY,
        Some("noload"),
    )?;
    mounted(&session_disk, "/session", "ext4", MsFlags::MS_NOSUID, None)?;
    fs::create_dir_all("/session/upper")?;
    fs::create_dir_all("/session/work")?;
    mounted(
        "overlay",
        "/root",
        "overlay",
        MsFlags::empty(),
        Some("lowerdir=/lower,upperdir=/session/upper,workdir=/session/work"),
    )?;
    for (source, target) in [
        ("/proc", "/root/proc"),
        ("/sys", "/root/sys"),
        ("/dev", "/root/dev"),
    ] {
        fs::create_dir_all(target)?;
        mount(
            Some(source),
            target,
            None::<&str>,
            MsFlags::MS_MOVE,
            None::<&str>,
        )
        .map_err(|errno| io::Error::other(format!("move {source}: {errno}")))?;
    }
    mounted(
        "devpts",
        "/root/dev/pts",
        "devpts",
        MsFlags::empty(),
        Some("mode=620,ptmxmode=666"),
    )?;
    mounted("tmpfs", "/root/dev/shm", "tmpfs", MsFlags::MS_NOSUID, None)?;
    mounted("tmpfs", "/root/tmp", "tmpfs", MsFlags::MS_NOSUID, None)?;
    mounted("tmpfs", "/root/run", "tmpfs", MsFlags::MS_NOSUID, None)?;
    // What has to outlast a stop and lies below one of those goes here.
    crate::memory::bind(
        Path::new(crate::memory::STORE),
        Path::new(&format!("/root{}", crate::memory::INSIDE)),
    )?;
    if seeded {
        // Mounted at one path on every launch, which the clone's alternate names.
        // The devices moved into the new root with `/dev`.
        mounted(
            &format!("/root{SEED_DISK}"),
            &format!("/root{SEED_PATH}"),
            "ext4",
            MsFlags::MS_RDONLY,
            Some("noload"),
        )?;
    }
    if tools {
        // The session disk is out of reach inside; its directory for what is
        // written to tool folders is not.
        fs::create_dir_all("/session/tools")?;
        fs::create_dir_all(format!("/root{}", crate::tools::WRITTEN))?;
        mount(
            Some("/session/tools"),
            format!("/root{}", crate::tools::WRITTEN).as_str(),
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(|errno| io::Error::other(format!("bind the tool writes: {errno}")))?;
    }
    // This binary stays reachable through /proc/self/exe after the change.
    std::os::unix::fs::chroot("/root")?;
    std::env::set_current_dir("/")
}

/// Ends every process but this one, the guest's first: each is asked, and
/// killed when [`END_GRACE`] has passed.
fn end_other_processes() {
    // Only the first process of a machine may signal everything.
    if nix::unistd::getpid().as_raw() != 1 {
        return;
    }
    let everyone = Pid::from_raw(-1);
    // Nobody left to signal is what this asks for.
    let _ = kill(everyone, Signal::SIGTERM);
    let deadline = Instant::now() + END_GRACE;
    // Every process left behind becomes this one's child, so no child left
    // means nothing runs.
    while let Ok(state) = waitpid(None, Some(WaitPidFlag::WNOHANG)) {
        if state == WaitStatus::StillAlive {
            if Instant::now() >= deadline {
                let _ = kill(everyone, Signal::SIGKILL);
            }
            thread::sleep(WAIT_POLL);
        }
    }
}

/// Puts the checkout at its path, on the session disk. One whose path lies in
/// memory is made in the disk's directory for it and shown at the path, unless
/// the home around it is kept there already.
fn check_out(checkout: &Checkout, user: Option<&GuestUser>) -> io::Result<()> {
    let path = Path::new(&checkout.path);
    let in_kept_home = user.is_some_and(|user| {
        let home = Path::new(&user.home);
        crate::memory::lies_in_memory(home) && path.starts_with(home)
    });
    if crate::memory::lies_in_memory(path) && !in_kept_home {
        let stored = crate::memory::stored(path);
        let mut on_disk = checkout.clone();
        on_disk.path = stored.to_string_lossy().into_owned();
        clone_once(&on_disk, user)?;
        crate::memory::bind(&stored, path)?;
    } else {
        clone_once(checkout, user)?;
    }
    crate::memory::require_disk(path)
}

/// Clones the seed at the checkout's path, unless an earlier launch did: the
/// work on the session disk stays as it was left. The clone is made aside and
/// moved there when it is complete, so one that failed or was cut off is made
/// again.
fn clone_once(checkout: &Checkout, user: Option<&GuestUser>) -> io::Result<()> {
    if Path::new(&checkout.path).join(".git").exists() {
        return Ok(());
    }
    let mut aside = checkout.clone();
    aside.path.push_str(".checking-out");
    match fs::remove_dir_all(&aside.path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    clone_seed(&aside, user)?;
    // Its files are on the disk before the name says it is complete.
    nix::unistd::sync();
    fs::rename(&aside.path, &checkout.path)
}

/// The clone of the seed with the session's branch and settings.
fn clone_seed(checkout: &Checkout, user: Option<&GuestUser>) -> io::Result<()> {
    if let (Some(user), Some(parent)) = (user, Path::new(&checkout.path).parent()) {
        crate::user::create_for(user, parent)?;
    }
    // The seed's files belong to the host user's number.
    git(&[
        "-c",
        "safe.directory=*",
        "clone",
        "-q",
        "--shared",
        "--no-checkout",
    ])
    .arg(SEED_PATH)
    .arg(&checkout.path)
    .status()
    .and_then(succeeded)?;
    let inside = |arguments: &[&str]| {
        git(&["-C"])
            .arg(&checkout.path)
            .args(arguments)
            .status()
            .and_then(succeeded)
    };
    inside(&["checkout", "-q", "-B", &checkout.branch, &checkout.commit])?;
    inside(&["config", "user.name", &checkout.author_name])?;
    inside(&["config", "user.email", &checkout.author_email])?;
    inside(&["config", "commit.gpgSign", "false"])?;
    if let Some(extra) = &checkout.extra_ref {
        inside(&["update-ref", &extra.name, &extra.commit])?;
    }
    // Nothing is fetched or pushed from inside.
    inside(&["remote", "remove", "origin"])?;
    // Made by the guest's root, and the user's to work in.
    match user {
        Some(user) => crate::user::give(user, Path::new(&checkout.path)),
        None => Ok(()),
    }
}

fn git(arguments: &[&str]) -> Command {
    let mut command = Command::new(GIT);
    command
        .args(arguments)
        .env_clear()
        .env("PATH", GUEST_PATH)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

fn succeeded(status: std::process::ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "the checkout cannot be prepared: git ended with {status}"
        )))
    }
}

/// Connects a stream to the host port `port`.
pub(crate) fn dial(port: VsockPort) -> io::Result<File> {
    let stream: OwnedFd = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    connect(stream.as_raw_fd(), &VsockAddr::new(HOST_CID, port.number()))?;
    Ok(File::from(stream))
}

/// The guest ports the host asked it to use.
#[derive(Clone, Copy)]
struct Ports {
    /// Carry the program's network to the host.
    network: bool,
    /// Forward the login listener to the host.
    login: bool,
}

/// Runs `program` on a new terminal and returns its exit status and the bytes
/// of terminal output sent to the host.
#[expect(
    clippy::too_many_arguments,
    reason = "unpacks the single Start control message for one guest session"
)]
fn serve(
    control: &mut File,
    program: &Program,
    size: Size,
    ports: Ports,
    checkout: Option<&Checkout>,
    user: Option<&GuestUser>,
    tools: &[ToolFolders],
    files: &[pohunek_sandbox::control::GuestFile],
) -> io::Result<(u8, u64)> {
    // Connected first: the host waits for it before it reads why a later step
    // failed. The socket stays usable in the new root.
    let mut to_host = dial(VsockPort::Terminal)?;
    let mut from_host = to_host.try_clone()?;
    enter_root(checkout.is_some(), !tools.is_empty())?;
    crate::user::name_machine()?;
    if let Some(user) = user {
        let home = Path::new(&user.home);
        if crate::memory::lies_in_memory(home) {
            crate::memory::bind(&crate::memory::stored(home), home)?;
        }
        crate::user::set_up(user)?;
    }
    // The root image and the seed come before the tool disks.
    let first = 1 + usize::from(checkout.is_some());
    crate::tools::mount_tools(tools, first, user)?;
    if let Some(checkout) = checkout {
        check_out(checkout, user)?;
    }
    if !files.is_empty() {
        let owner = user.map(|user| (user.uid, user.gid));
        pohunek_sandbox::control::write_guest_files_under(Path::new("/"), files, owner)?;
    }
    if ports.network {
        crate::network::start(dial)?;
    }
    if ports.login {
        crate::login::start(dial)?;
    }
    if let Some((_, path)) = program
        .env
        .iter()
        .find(|(name, _)| name == HOOK_SOCKET_VARIABLE)
    {
        listen_for_hooks(Path::new(path))?;
        if let Some(user) = user {
            // Connecting needs the right to write to the socket.
            lchown(path, Some(user.uid), Some(user.gid))?;
        }
    }

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let slave_path = ptsname(&master, Vec::new())?;
    let slave_path = slave_path
        .into_string()
        .map_err(|_bytes| io::Error::other("the terminal path is not text"))?;
    let mut master = File::from(master);
    resize(&master, size)?;

    let account = user.map_or_else(
        || "-".to_owned(),
        |user| format!("{}:{}", user.uid, user.gid),
    );
    let named = user.into_iter().flat_map(|user| {
        [
            ("USER", user.name.as_str()),
            ("LOGNAME", user.name.as_str()),
            ("HOME", user.home.as_str()),
        ]
    });
    let child = Command::new("/proc/self/exe")
        .arg(BECOME_PROGRAM)
        .arg(&slave_path)
        .arg(&program.cwd)
        .arg(account)
        .args(&program.argv)
        .env_clear()
        .envs(program.env.iter().map(|(name, value)| (name, value)))
        .envs(named)
        .envs(search_path(program, tools))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let child = Pid::from_raw(
        i32::try_from(child.id()).map_err(|_overflow| io::Error::other("no process id"))?,
    );

    let (drained, output_ended) = mpsc::channel();
    let mut output = master.try_clone()?;
    let sent = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&sent);
    thread::spawn(move || {
        copy(&mut output, &mut to_host, &counted);
        let _ = drained.send(());
    });
    let mut input = master.try_clone()?;
    thread::spawn(move || copy(&mut from_host, &mut input, &AtomicU64::new(0)));

    let mut messages = control.try_clone()?;
    let (commands, incoming) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(message) = receive::<HostMessage>(&mut messages, MAX_HOST_MESSAGE_BYTES) {
            if commands.send(message).is_err() {
                break;
            }
        }
    });

    let status = supervise(child, &mut master, &incoming, checkout)?;
    // The last output is still in the terminal; its reader ends when no
    // process holds the terminal any more.
    let _ = output_ended.recv_timeout(DRAIN_DEADLINE);
    Ok((status, sent.load(Ordering::Acquire)))
}

/// Listens where the program's hooks report, and carries each report and its
/// answer over the hook port.
fn listen_for_hooks(socket: &Path) -> io::Result<()> {
    if let Some(directory) = socket.parent() {
        fs::create_dir_all(directory)?;
    }
    // The session disk can hold the socket of an earlier launch.
    match fs::remove_file(socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(socket)?;
    thread::spawn(move || {
        for hook in listener.incoming() {
            let Ok(hook) = hook else {
                break;
            };
            // A report that cannot be carried ends its connection; the hook
            // sees that as the failure.
            thread::spawn(move || carry_hook(hook));
        }
    });
    Ok(())
}

fn carry_hook(mut hook: UnixStream) -> io::Result<()> {
    let limit = u64::try_from(MAX_HOOK_BYTES).unwrap_or(u64::MAX);
    let mut report = Vec::new();
    BufReader::new((&hook).take(limit)).read_until(b'\n', &mut report)?;
    let mut host = dial(VsockPort::Hooks)?;
    host.write_all(&report)?;
    let mut answer = Vec::new();
    BufReader::new((&mut host).take(limit)).read_until(b'\n', &mut answer)?;
    hook.write_all(&answer)
}

/// An export that runs beside the program.
#[derive(Clone, Copy)]
struct Running {
    process: Pid,
    /// When it is ended.
    deadline: Instant,
    /// The newest request made before it started.
    request: u32,
}

impl Running {
    /// `None` when there is nothing to export or the export cannot start: the
    /// host then gets no answer and says so.
    fn start(checkout: Option<&Checkout>, request: u32) -> Option<Self> {
        let started = start_export(checkout?, "live", request).ok()?;
        let process = i32::try_from(started.id()).ok()?;
        Some(Self {
            process: Pid::from_raw(process),
            deadline: Instant::now() + EXPORT_DEADLINE,
            request,
        })
    }
}

/// Waits for `child`, applying the host's messages, and reaps every other
/// process that ends, as the first process of a machine must.
fn supervise(
    child: Pid,
    terminal: &mut File,
    incoming: &mpsc::Receiver<HostMessage>,
    checkout: Option<&Checkout>,
) -> io::Result<u8> {
    let mut kill_at = None;
    // The export the host asked for. This loop reaps it.
    let mut export: Option<Running> = None;
    // The newest request the host made.
    let mut asked = 0;
    loop {
        let ended = match waitpid(None, Some(WaitPidFlag::WNOHANG))? {
            WaitStatus::Exited(process, status) => {
                Some((process, u8::try_from(status).unwrap_or(u8::MAX)))
            }
            WaitStatus::Signaled(process, signal, _) => Some((
                process,
                u8::try_from(128 + signal as i32).unwrap_or(u8::MAX),
            )),
            WaitStatus::StillAlive => None,
            _ => continue,
        };
        if let Some((process, status)) = ended {
            if let Some(ended) = export.filter(|running| running.process == process) {
                // A request that came while it ran may be for newer files.
                export = (asked > ended.request && kill_at.is_none())
                    .then(|| Running::start(checkout, asked))
                    .flatten();
            } else if process == child {
                // The final export follows, and only one runs at a time.
                if let Some(running) = export {
                    let _ = killpg(running.process, Signal::SIGKILL);
                    let _ = waitpid(running.process, None);
                }
                return Ok(status);
            }
            continue;
        }
        if let Some(running) = export {
            if Instant::now() >= running.deadline {
                // Reaped on a later turn.
                let _ = killpg(running.process, Signal::SIGKILL);
            }
        }
        if kill_at.is_some_and(|at| Instant::now() >= at) {
            // Gone already is what this asks for.
            let _ = killpg(child, Signal::SIGKILL);
        }
        match incoming.recv_timeout(WAIT_POLL) {
            Ok(HostMessage::Resize { size }) => resize(terminal, size)?,
            Ok(HostMessage::Stop { grace_ms }) => {
                // The program leads its own session, so its group is it.
                let _ = killpg(child, Signal::SIGTERM);
                kill_at = Instant::now().checked_add(Duration::from_millis(grace_ms));
            }
            // No host left to stop the program later.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = killpg(child, Signal::SIGKILL);
                thread::sleep(WAIT_POLL);
            }
            // One export at a time: a later request is served by the next one.
            Ok(HostMessage::Export { request }) => {
                asked = asked.max(request);
                if export.is_none() && kill_at.is_none() {
                    export = Running::start(checkout, asked);
                }
            }
            // Only the first message starts a program; a probe belongs to no
            // session.
            Ok(HostMessage::Start { .. } | HostMessage::ProbeTools { .. })
            | Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// `PATH` with the program directories of the tool folders in front.
fn search_path(program: &Program, tools: &[ToolFolders]) -> Option<(&'static str, String)> {
    let mut directories: Vec<&str> = tools
        .iter()
        .flat_map(|disk| disk.bins.iter().map(String::as_str))
        .collect();
    if directories.is_empty() {
        return None;
    }
    let inherited = program.env.iter().find(|(name, _)| name == "PATH");
    directories.push(inherited.map_or(GUEST_PATH, |(_, value)| value.as_str()));
    Some(("PATH", directories.join(":")))
}

/// The letter of the virtio disk with this place in the host's order.
pub(crate) fn disk_letter(place: usize) -> io::Result<char> {
    DISK_LETTERS
        .chars()
        .nth(place)
        .ok_or_else(|| io::Error::other("the machine has too many disks"))
}

fn number(text: &str) -> io::Result<u32> {
    text.parse().map_err(io::Error::other)
}

fn resize(terminal: &File, size: Size) -> io::Result<()> {
    tcsetwinsize(
        terminal,
        Winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok(())
}

/// Copies until either side ends, adding what it wrote to `written`. A terminal
/// whose last process closed it reports an error rather than an end, so both
/// finish the copy.
fn copy(from: &mut File, to: &mut File, written: &AtomicU64) {
    let mut buffer = [0; TERMINAL_BUFFER_BYTES];
    loop {
        match from.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if to.write_all(&buffer[..read]).is_err() {
                    break;
                }
                written.fetch_add(read.try_into().unwrap_or(u64::MAX), Ordering::Release);
            }
        }
    }
}

/// The child's half: takes a session of its own with the terminal as its
/// controlling terminal, and replaces itself with the program.
fn become_program(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> io::Error {
    let prepared = || -> io::Result<Command> {
        let missing = || io::Error::other("no terminal, directory or program");
        let terminal = arguments.next().ok_or_else(missing)?;
        let cwd = arguments.next().ok_or_else(missing)?;
        let account = arguments.next().ok_or_else(missing)?;
        let account = account
            .to_str()
            .and_then(|account| account.split_once(':'))
            .map(|(uid, gid)| Ok::<_, io::Error>((number(uid)?, number(gid)?)))
            .transpose()?;
        let program = arguments.next().ok_or_else(missing)?;
        setsid()?;
        // A session leader without a controlling terminal takes the first one
        // it opens.
        let terminal = File::options().read(true).write(true).open(terminal)?;
        let mut command = Command::new(program);
        if let Some((uid, gid)) = account {
            // The terminal is the user's to open again by name.
            fchown(&terminal, Some(uid), None)?;
            // With no supplementary group of the guest's root left.
            command.uid(uid).gid(gid);
        }
        command
            .args(arguments)
            .current_dir(cwd)
            .stdin(terminal.try_clone()?)
            .stdout(terminal.try_clone()?)
            .stderr(terminal);
        Ok(command)
    };
    match prepared() {
        Ok(mut command) => command.exec(),
        Err(error) => error,
    }
}
