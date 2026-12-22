//! Runs one durable pohunek session worker.

use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use pohunek_platform::paths::{validate_socket_path, BasePaths, Platform, SocketKind};
use pohunek_service_config::ServiceConfig;
use pohunek_session_worker::{
    load_service_config, log_unknown_service_keys, Server, ServerArgs, WorkerConfig, WorkerError,
};
use tracing::{event, Level};
use tracing_subscriber::prelude::*;

/// Random bytes in a worker process identifier.
const WORKER_ID_RANDOM_BYTES: usize = 16;

/// Sole argument that prints the binary name and version and exits.
///
/// `pohunek service install` runs it to confirm a staged executable before
/// referencing it, so it must work without any environment or paths.
const VERSION_FLAG: &str = "--version";

/// Name of the runtime's blocking-pool threads; within the 15 bytes Linux
/// keeps of a thread name, so `/proc/<pid>/task/*/comm` shows it whole.
const BLOCKING_THREAD_NAME: &str = "sessiond-block";

fn main() -> ExitCode {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if arguments.len() == 1 && arguments[0] == VERSION_FLAG {
        return print_version();
    }
    if arguments.len() == 1 && arguments[0] == "--protocol-info" {
        return print_protocol_info();
    }
    // One worker serves one session, so its async work runs on this thread
    // alone. Every wait that can block (PTY reads, child waits, journal and
    // PTY writes, process-table scans) runs on a dedicated thread or the
    // blocking pool, never on the runtime thread.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name(BLOCKING_THREAD_NAME)
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("pohunek-sessiond: failed to initialize runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pohunek-sessiond: fatal: {error}");
            event!(
                name: "worker.process.failed",
                Level::ERROR,
                error.type = "worker",
                error.message = %error,
                "session worker failed: {{error.message}}",
            );
            ExitCode::FAILURE
        }
    }
}

/// Prints machine-readable worker capabilities without initializing the runtime.
fn print_protocol_info() -> ExitCode {
    use std::io::Write as _;

    let range = pohunek_worker_protocol::SUPPORTED_RANGE;
    let info = serde_json::json!({
        "schema_version": pohunek_worker_protocol::WORKER_DIAGNOSTIC_SCHEMA_VERSION,
        "binary": "pohunek-sessiond",
        "version": env!("CARGO_PKG_VERSION"),
        "journal_schema_version": pohunek_session_worker::JOURNAL_SCHEMA_VERSION,
        "worker_protocol": {
            "minimum": range.minimum().get(),
            "maximum": range.maximum().get(),
        },
    });
    let output = match serde_json::to_vec(&info) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("pohunek-sessiond: failed to encode protocol info: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut stdout = std::io::stdout().lock();
    match stdout
        .write_all(&output)
        .and_then(|()| stdout.write_all(b"\n"))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pohunek-sessiond: failed to print protocol info: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Prints `pohunek-sessiond <version>` for the installer.
fn print_version() -> ExitCode {
    use std::io::Write as _;

    match writeln!(
        std::io::stdout(),
        "pohunek-sessiond {}",
        env!("CARGO_PKG_VERSION")
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pohunek-sessiond: failed to print the version: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), WorkerError> {
    let cli = Cli::parse(std::env::args().skip(1))?;
    let paths = BasePaths::resolve()?;
    let service = match &cli.service_config {
        Some(service_config) => {
            let executable =
                std::env::current_exe().map_err(|source| WorkerError::Executable { source })?;
            Some(load_service_config(
                service_config,
                rustix::process::geteuid().as_raw(),
                &paths,
                &executable,
            )?)
        }
        None => None,
    };
    let worker_id = match cli.worker_id {
        Some(worker_id) => worker_id,
        None => generate_worker_id()?,
    };
    let socket_path = paths
        .worker_socket(&cli.session_id)
        .map_err(WorkerError::Paths)?
        .ok_or_else(|| WorkerError::InvalidSessionId(cli.session_id.clone()))?;
    let journal_path = paths
        .worker_journal(&cli.session_id, &worker_id)
        .ok_or_else(|| WorkerError::InvalidWorkerId(worker_id.clone()))?;
    let daemon_socket_path = cli.daemon_socket_path.unwrap_or(paths.socket);
    validate_socket_path(
        &daemon_socket_path,
        Platform::current()?,
        SocketKind::Daemon,
    )?;
    let _log_guard = init_logging(&paths.log_dir, &cli.session_id)?;
    if let Some(service) = &service {
        log_unknown_service_keys(service);
    }
    let hook_trace_path = paths
        .log_dir
        .join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME);

    let server = Server::bind(ServerArgs {
        session_id: cli.session_id.clone(),
        worker_id: worker_id.clone(),
        generation: cli.generation.clone(),
        socket_path,
        journal_path,
        daemon_socket_path,
        hook_trace_path,
        config: worker_config(service.as_ref()),
    })
    .await?;
    notify_systemd("READY=1\nSTATUS=Waiting for daemon initialization")?;
    event!(
        name: "worker.bootstrap.ready",
        Level::INFO,
        session.id = %cli.session_id,
        worker.id = %worker_id,
        worker.generation = %cli.generation,
        "worker bootstrap ready for {{session.id}} as {{worker.id}} generation {{worker.generation}}",
    );
    server.serve().await
}

/// Builds the worker policy for a run with or without `--service-config`.
///
/// A supervised worker expires an uninitialized bootstrap after the recorded
/// `deadlines.worker_initialize_ms`, the same window the daemon waits before
/// retiring its job. A dev/test worker started as a direct child keeps the
/// [`WorkerConfig::new`] bootstrap window, which the daemon's subprocess
/// contract (`DEV_WORKER_INITIALIZE`) deliberately exceeds.
fn worker_config(service: Option<&ServiceConfig>) -> WorkerConfig {
    let mut config = WorkerConfig::new();
    if let Some(service) = service {
        config.initialize_deadline = service.deadlines().worker_initialize;
    }
    config
}

#[derive(Debug)]
struct Cli {
    session_id: String,
    generation: String,
    worker_id: Option<String>,
    daemon_socket_path: Option<PathBuf>,
    service_config: Option<PathBuf>,
}

impl Cli {
    fn parse(arguments: impl IntoIterator<Item = String>) -> Result<Self, WorkerError> {
        let mut arguments = arguments.into_iter();
        let mut session_id = None;
        let mut generation = None;
        let mut worker_id = None;
        let mut daemon_socket_path = None;
        let mut service_config = None;
        while let Some(argument) = arguments.next() {
            let slot = match argument.as_str() {
                "--session-id" => &mut session_id,
                "--worker-generation" => &mut generation,
                "--worker-id" => &mut worker_id,
                "--daemon-socket-path" => &mut daemon_socket_path,
                "--service-config" => &mut service_config,
                VERSION_FLAG => {
                    return Err(WorkerError::Protocol(format!(
                        "{VERSION_FLAG} must be the only argument"
                    )));
                }
                _ => {
                    return Err(WorkerError::Protocol(format!(
                        "unknown worker argument `{argument}`"
                    )));
                }
            };
            if slot.is_some() {
                return Err(WorkerError::Protocol(format!(
                    "argument {argument} was given more than once"
                )));
            }
            *slot = Some(arguments.next().ok_or_else(|| {
                WorkerError::Protocol(format!("argument {argument} requires a value"))
            })?);
        }
        let session_id = session_id.ok_or_else(|| {
            WorkerError::Protocol("required argument --session-id is missing".to_owned())
        })?;
        if pohunek_platform::paths::valid_worker_session_id(&session_id).is_none() {
            return Err(WorkerError::InvalidSessionId(session_id));
        }
        let generation = generation.ok_or_else(|| {
            WorkerError::Protocol("required argument --worker-generation is missing".to_owned())
        })?;
        if pohunek_platform::paths::valid_worker_generation(&generation).is_none() {
            return Err(WorkerError::InvalidGeneration(generation));
        }
        if worker_id
            .as_deref()
            .is_some_and(|id| pohunek_platform::paths::valid_worker_id(id).is_none())
        {
            return Err(WorkerError::InvalidWorkerId(worker_id.unwrap_or_default()));
        }
        let service_config = service_config.map(PathBuf::from);
        if let Some(path) = service_config.as_ref().filter(|path| !path.is_absolute()) {
            return Err(WorkerError::Protocol(format!(
                "argument --service-config must be an absolute path, got {}",
                path.display()
            )));
        }
        Ok(Self {
            session_id,
            generation,
            worker_id,
            daemon_socket_path: daemon_socket_path.map(PathBuf::from),
            service_config,
        })
    }
}

fn init_logging(
    log_dir: &Path,
    session_id: &str,
) -> Result<tracing_appender::non_blocking::WorkerGuard, WorkerError> {
    let writer = pohunek_platform::logging::Writer::open(
        log_dir,
        pohunek_platform::logging::config::worker_files(session_id)?,
        pohunek_platform::logging::config::worker_policy()?,
    )?;
    let (writer, guard) = tracing_appender::non_blocking(writer);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_ansi(false)
                .with_writer(writer),
        )
        .try_init()
        .map_err(|error| {
            WorkerError::Protocol(format!("logging initialization failed: {error}"))
        })?;
    Ok(guard)
}

fn notify_systemd(message: &str) -> Result<(), WorkerError> {
    let Some(socket) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    let path = PathBuf::from(socket);
    let datagram = UnixDatagram::unbound().map_err(|source| WorkerError::Socket {
        path: path.clone(),
        source,
    })?;

    #[cfg(target_os = "linux")]
    if let Some(name) = path.as_os_str().as_encoded_bytes().strip_prefix(b"@") {
        use std::os::linux::net::SocketAddrExt;

        let address =
            std::os::unix::net::SocketAddr::from_abstract_name(name).map_err(|source| {
                WorkerError::Socket {
                    path: path.clone(),
                    source,
                }
            })?;
        datagram
            .send_to_addr(message.as_bytes(), &address)
            .map(|_| ())
            .map_err(|source| WorkerError::Socket { path, source })?;
        return Ok(());
    }

    datagram
        .connect(&path)
        .and_then(|()| datagram.send(message.as_bytes()).map(|_| ()))
        .map_err(|source| WorkerError::Socket { path, source })
}

fn generate_worker_id() -> Result<String, WorkerError> {
    let mut bytes = [0_u8; WORKER_ID_RANDOM_BYTES];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|source| WorkerError::Filesystem {
            path: PathBuf::from("/dev/urandom"),
            source,
        })?;
    let mut id = String::from("worker-");
    for byte in bytes {
        write!(&mut id, "{byte:02x}").expect("writing to String is infallible");
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use pohunek_service_config::{ConfigSpec, Deadlines, ServiceConfig};
    use pohunek_session_worker::WorkerConfig;

    use super::worker_config;

    /// A service configuration whose deadlines differ from every worker default.
    fn service_config(worker_initialize: Duration) -> ServiceConfig {
        let other = worker_initialize + Duration::from_millis(1);
        ServiceConfig::new(ConfigSpec {
            prefix: PathBuf::from("/home/u/.local"),
            active_version: "1.2.3".to_owned(),
            uid: 1000,
            state_root: PathBuf::from("/home/u/.local/state/pohunek"),
            runtime_root: PathBuf::from("/run/user/1000/pohunek"),
            session_tmp_root: PathBuf::from("/home/u/.cache/pohunek/session-tmp"),
            deadlines: Deadlines {
                worker_connect: other,
                worker_initialize,
                launchctl_command: other,
                worker_exit_timeout: other,
                daemon_exit_timeout: other,
                daemon_restart_throttle: other,
                registry_shutdown: other,
                create_drain: other,
                driver_shutdown: other,
                event_log_flush: other,
                worker_send: pohunek_service_config::DEFAULT_WORKER_SEND,
                worker_answer: pohunek_service_config::DEFAULT_WORKER_ANSWER,
            },
            environment_allowlist: vec!["PATH".to_owned()],
            search_path: pohunek_platform::shell_env::SearchPath::default(),
            sweep_grace: other,
            input_timing: pohunek_service_config::DEFAULT_INPUT_TIMING,
            wait_timing: pohunek_service_config::DEFAULT_WAIT_TIMING,
            hook_stderr_tail_bytes: pohunek_service_config::DEFAULT_HOOK_STDERR_TAIL_BYTES,
            hook_required: Vec::new(),
            trusted_repositories: Vec::new(),
            event_retention: pohunek_service_config::DEFAULT_EVENT_RETENTION,
            inventory_probe: pohunek_service_config::DEFAULT_INVENTORY_PROBE,
            worker_journal_max_age: pohunek_service_config::DEFAULT_WORKER_JOURNAL_MAX_AGE,
            notifications: pohunek_service_config::DEFAULT_NOTIFICATION_SETTINGS,
            subscriptions: pohunek_service_config::DEFAULT_SUBSCRIPTION_SETTINGS,
            memory_bounds: pohunek_service_config::MemoryBounds::default(),
            memory_watch: pohunek_service_config::DEFAULT_MEMORY_WATCH,
            loss_group_window: pohunek_service_config::DEFAULT_LOSS_GROUP_WINDOW,
            attach_ownership: pohunek_service_config::DEFAULT_ATTACH_OWNERSHIP,
            recovery_note: pohunek_service_config::DEFAULT_RECOVERY_NOTE,
            move_limits: pohunek_service_config::DEFAULT_MOVE_LIMITS,
            open_files: 8192,
        })
        .expect("valid service configuration")
    }

    #[test]
    fn a_supervised_worker_uses_the_recorded_initialize_deadline() {
        let defaults = WorkerConfig::new();
        let recorded = defaults.initialize_deadline + Duration::from_secs(15);

        let config = worker_config(Some(&service_config(recorded)));

        assert_eq!(config.initialize_deadline, recorded);
        assert_eq!(
            config,
            WorkerConfig {
                initialize_deadline: recorded,
                ..defaults
            },
            "only the bootstrap window follows service.toml"
        );
        config.validate().expect("valid worker policy");
    }

    #[test]
    fn a_dev_worker_keeps_the_default_initialize_deadline() {
        assert_eq!(worker_config(None), WorkerConfig::new());
    }
}
