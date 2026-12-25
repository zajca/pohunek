//! `pohunek sandbox`: whether this computer can run sandboxed sessions, and
//! the one command that sets it up.
//!
//! The daemon names the files and checks each against its own pins. This
//! command fetches and unpacks them into a directory of its own, which it
//! removes afterwards.

// Rust guideline compliant 2026-12-22

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, IsTerminal as _, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Subcommand;
use protocol::{
    method, ErrorClass, ProtocolError, SandboxDownload, SandboxFile, SandboxPacking,
    SandboxSetupParams, SandboxSetupState, SandboxStatus, SessionDiffResult, SessionSandbox,
    SANDBOX_UNAVAILABLE_CODE,
};
use sha2::{Digest as _, Sha256};

use crate::client::Client;
use crate::commands::plugin::sanitize;
use crate::commands::plugin_index::{checked_url, redirect_policy};
use crate::commands::render_json;
use crate::commands::session::{connect_for_new, start_answering, NewArgs};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::Target;

#[path = "sandbox_take.rs"]
mod take;

/// How long the server may take to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a download may stand still; the largest one has no deadline as a
/// whole, so a slow line still finishes.
const STALL_TIMEOUT: Duration = Duration::from_mins(1);
/// How long the daemon may take to check the files and the host.
const SETUP_RESPONSE_TIMEOUT: Duration = Duration::from_mins(15);
const MIB: u64 = 1024 * 1024;
/// Set for a program that runs inside a session.
const SESSION_ID_VARIABLE: &str = "POHUNEK_SESSION_ID";

/// Writes the diff of `session_id` to stdout, and to stderr what it leaves
/// out, so that a piped diff holds only the diff.
pub(super) fn print_diff(result: &SessionDiffResult, session_id: &str, host: &str) {
    let named = named_from(host, session_id);
    if result.truncated {
        eprintln!("warning: diff for session {session_id} was truncated to fit the size cap");
    }
    // A sandbox's guest wrote the files, so a terminal is given none of what
    // it would act on; a pipe gets the diff as it is.
    if result.sandbox.is_some() && io::stdout().is_terminal() {
        print!("{}", inert(&result.diff));
    } else {
        print!("{}", result.diff);
    }
    // After the diff, so that no line the guest wrote follows the command the
    // note ends with. A failed flush shows with the next write.
    let _ = io::stdout().flush();
    if let Some(note) = &result.note {
        let command = "pohunek sandbox take";
        eprintln!(
            "{}",
            note.replace(
                &format!("{command} {session_id} "),
                &format!("{command} {named} ")
            )
        );
    }
}

/// Session `id` of `host` as the owner names it in a command from here.
pub(super) fn named_from(host: &str, id: &str) -> String {
    if crate::target::is_local_host(host) {
        id.to_owned()
    } else {
        format!("{host}/{id}")
    }
}

/// `text` with what a terminal acts on written out: control characters other
/// than newline and tab, and the characters that reorder what is shown.
fn inert(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for character in text.chars() {
        let acts = match character {
            '\n' | '\t' => false,
            '\u{61c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => true,
            other => other.is_control(),
        };
        if acts {
            shown.extend(character.escape_default());
        } else {
            shown.push(character);
        }
    }
    shown
}

pub(crate) use take::on_host;

/// `pohunek sandbox` subcommands.
#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Say whether this computer can run sandboxed sessions, and what a setup
    /// still needs.
    Status {
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Create or fast-forward a branch with the work of a sandboxed session.
    Take(take::Args),
    /// Download the sandbox files and check this computer, once.
    Setup {
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Register, list or remove the credentials a sandboxed session may use.
    Login {
        #[command(subcommand)]
        action: super::sandbox_login::Action,
    },
    /// Alias for `sandbox login rm`.
    Logout(super::sandbox_login::RemoveArgs),
}

impl Action {
    pub(crate) fn wants_json(&self) -> bool {
        match self {
            Self::Status { json } | Self::Setup { json } => *json,
            Self::Take(args) => args.json,
            Self::Login { action } => action.wants_json(),
            Self::Logout(args) => args.json,
        }
    }

    /// The session the action names, whose host it then runs on.
    pub(crate) fn target(&self) -> Option<&Target> {
        match self {
            Self::Status { .. } | Self::Setup { .. } | Self::Login { .. } | Self::Logout(_) => None,
            Self::Take(args) => Some(&args.target),
        }
    }
}

/// Run a `sandbox` subcommand against the daemon of `host`.
///
/// # Errors
///
/// Returns [`CliError`] when the daemon cannot be asked, a download fails or is
/// not the pinned file, or `setup` is asked to run on another host.
pub(crate) async fn run(host: &str, paths: &Paths, action: Action) -> Result<ExitCode, CliError> {
    match action {
        Action::Status { json } => {
            let mut client =
                Client::connect_with_request_timeout(host, paths, SETUP_RESPONSE_TIMEOUT).await?;
            let status = client.call::<method::SandboxStatusMethod>(()).await?;
            report(&status, json)
        }
        Action::Take(args) => take::run(host, paths, args).await,
        Action::Login { action } => super::sandbox_login::run(host, paths, action).await,
        Action::Logout(args) => super::sandbox_login::run(host, paths, args.into_action()).await,
        Action::Setup { json } => {
            if !crate::target::is_local_host(host) {
                return Err(unavailable(
                    "the sandbox is set up on the computer that runs the sessions",
                    &format!("run `pohunek sandbox setup` on {host}"),
                ));
            }
            report(&setup(paths, json).await?, json)
        }
    }
}

async fn setup(paths: &Paths, json: bool) -> Result<SandboxStatus, CliError> {
    let mut client = Client::connect_with_request_timeout(
        crate::target::LOCAL_HOST,
        paths,
        SETUP_RESPONSE_TIMEOUT,
    )
    .await?;
    let status = client.call::<method::SandboxStatusMethod>(()).await?;
    install(&mut client, paths, status, json).await
}

/// Installs what `status` says is missing, and returns the status after it.
async fn install(
    client: &mut Client,
    paths: &Paths,
    status: SandboxStatus,
    json: bool,
) -> Result<SandboxStatus, CliError> {
    let fetched = match status.state {
        SandboxSetupState::NotSetUp if !status.downloads.is_empty() => {
            if !json {
                eprintln!("Downloading {} MB.", download_mib(&status.downloads));
            }
            Some(fetch_all(paths, &status.downloads).await?)
        }
        SandboxSetupState::NotSetUp | SandboxSetupState::Ready => None,
        _ => return Ok(status),
    };
    let params = SandboxSetupParams {
        source_directory: fetched
            .as_ref()
            .map(|directory| utf8(directory.path()))
            .transpose()?,
    };
    client.call::<method::SandboxSetup>(params).await
}

/// One line for a session's sandbox: its branch and the commit it started from.
pub(crate) fn summary(sandbox: &SessionSandbox) -> String {
    let branch = sanitize(&sandbox.branch);
    let mut text = match sandbox.base_commit.get(..12) {
        Some(commit) => format!("branch {branch} from {}", sanitize(commit)),
        None => format!("branch {branch}"),
    };
    for refused in &sandbox.refused {
        // The host is the guest's own text, so it is shown quoted.
        let port = refused.port.map(|port| format!(" port {port}"));
        let _ = write!(
            text,
            "\n  refused: {:?}{}: {}",
            refused.host,
            port.unwrap_or_default(),
            sanitize(&refused.reason)
        );
    }
    text
}

fn download_mib(downloads: &[SandboxDownload]) -> u64 {
    let bytes: u64 = downloads.iter().map(|download| download.bytes).sum();
    bytes.div_ceil(MIB)
}

/// Whether this process may ask before a download: a person at a terminal,
/// not a script, a `--json` consumer or a program inside a session.
pub(crate) fn may_ask(json: bool) -> bool {
    !json
        && io::stdin().is_terminal()
        && io::stderr().is_terminal()
        && std::env::var_os(SESSION_ID_VARIABLE).is_none()
}

/// Asks `question` on the terminal.
pub(crate) fn confirm_on_terminal(question: &str) -> bool {
    eprint!("{question}");
    // A prompt that cannot be flushed still takes its answer.
    let _ = io::stderr().flush();
    answered_yes(&mut io::stdin().lock())
}

/// Asks `question` on the terminal before something is deleted: only a typed
/// yes is one.
pub(crate) fn confirm_loss(question: &str) -> bool {
    eprint!("{question}");
    // A prompt that cannot be flushed still takes its answer.
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin().read_line(&mut line).is_ok()
        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// The answer read from `input`: an empty line is yes, the end of input no.
fn answered_yes(input: &mut impl io::BufRead) -> bool {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "" | "y" | "yes"),
    }
}

/// Makes the sandbox of `host` usable before a sandboxed session is created
/// there, asking once before a download through `confirm`; without one, a
/// download refuses. Returns whether a setup ran.
///
/// # Errors
///
/// Returns `sandbox_unavailable` with the one remedy when the host cannot run
/// the session, and the errors of the setup.
pub(crate) async fn ready_for_create(
    host: &str,
    paths: &Paths,
    confirm: Option<fn(&str) -> bool>,
) -> Result<bool, CliError> {
    let mut client =
        Client::connect_with_request_timeout(host, paths, SETUP_RESPONSE_TIMEOUT).await?;
    let status = client.call::<method::SandboxStatusMethod>(()).await?;
    match status.state {
        // A daemon that runs no sandbox refuses the create itself.
        SandboxSetupState::Ready | SandboxSetupState::Off => return Ok(false),
        SandboxSetupState::NotSetUp if crate::target::is_local_host(host) => {}
        // With nothing to fetch, the daemon runs the checks again at the create.
        SandboxSetupState::NotSetUp if status.downloads.is_empty() => return Ok(false),
        SandboxSetupState::NotSetUp => {
            return Err(unavailable(
                "the sandbox is not set up",
                &format!("run `pohunek sandbox setup` on {host}"),
            ));
        }
        _ => return Err(not_ready(&status)),
    }
    if !status.downloads.is_empty() {
        let question = format!(
            "The sandbox is not set up. Download {} MB and set it up now? [Y/n] ",
            download_mib(&status.downloads)
        );
        if !confirm.is_some_and(|confirm| confirm(&question)) {
            return Err(unavailable(
                "the sandbox is not set up",
                "run `pohunek sandbox setup`",
            ));
        }
    }
    let status = install(&mut client, paths, status, confirm.is_none()).await?;
    if status.state == SandboxSetupState::Ready {
        Ok(true)
    } else {
        Err(not_ready(&status))
    }
}

/// `session.new`, with the setup of `--sandbox` for a project that requires a
/// sandbox the client did not ask for.
///
/// # Errors
///
/// Those of the create and of [`ready_for_create`].
pub(super) async fn start_setting_up(
    client: &mut Client,
    host: &str,
    paths: &Paths,
    args: &NewArgs,
    json: bool,
) -> Result<protocol::SessionNewResult, CliError> {
    match start_answering(client, host, args, json).await {
        Err(CliError::Protocol(error))
            if !args.sandbox && error.code == SANDBOX_UNAVAILABLE_CODE =>
        {
            let confirm = may_ask(json).then_some(confirm_on_terminal as _);
            if !ready_for_create(host, paths, confirm).await? {
                return Err(CliError::Protocol(error));
            }
            *client = connect_for_new(host, paths, args).await?;
            start_answering(client, host, args, json).await
        }
        result => result,
    }
}

fn not_ready(status: &SandboxStatus) -> CliError {
    unavailable(
        status.what.as_deref().unwrap_or("the sandbox is not ready"),
        status
            .remedy
            .as_deref()
            .unwrap_or("run `pohunek sandbox status`"),
    )
}

fn report(status: &SandboxStatus, json: bool) -> Result<ExitCode, CliError> {
    if json {
        print!("{}", render_json(status)?);
    } else if status.state == SandboxSetupState::Ready {
        println!(
            "The sandbox is ready (Firecracker {}).",
            status.version.as_deref().unwrap_or("of an unknown version")
        );
        if let Some(limits) = status.limits {
            println!(
                "Each session gets {} processors, {} MiB of memory and a disk of up to {} MiB.",
                limits.cpus, limits.memory_mib, limits.disk_mib
            );
        }
        if let Some(image) = &status.image {
            println!("Root image: sha256:{}", sanitize(image));
        }
        for note in &status.tools_left_out {
            println!("{}", sanitize(note));
        }
    } else {
        println!(
            "The sandbox is not ready: {}.",
            status
                .what
                .as_deref()
                .unwrap_or("the daemon gave no reason")
        );
        if let Some(remedy) = &status.remedy {
            println!("To fix it: {remedy}");
        }
    }
    if let (false, Some(warning)) = (json, &status.kernel_warning) {
        println!("Warning: {}", sanitize(warning));
    }
    Ok(if status.state == SandboxSetupState::Ready {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn unavailable(what: &str, remedy: &str) -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_UNAVAILABLE_CODE,
        what,
        Some(remedy.to_owned()),
    ))
}

fn failed(what: &str, error: impl std::fmt::Display) -> CliError {
    unavailable(
        &format!("{what}: {error}"),
        "run `pohunek sandbox setup` again",
    )
}

fn utf8(path: &Path) -> Result<String, CliError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| failed("the download directory", "its path is not UTF-8"))
}

/// Downloads and unpacks every file into a new directory under the cache
/// directory, which the returned guard removes.
async fn fetch_all(
    paths: &Paths,
    downloads: &[SandboxDownload],
) -> Result<tempfile::TempDir, CliError> {
    fs::create_dir_all(&paths.cache_dir)
        .map_err(|error| failed("the cache directory cannot be created", error))?;
    let directory = tempfile::Builder::new()
        .prefix("sandbox-")
        .tempdir_in(&paths.cache_dir)
        .map_err(|error| failed("the download directory cannot be created", error))?;
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(redirect_policy())
        .build()
        .map_err(|error| failed("the HTTP client cannot start", error))?;
    for (index, download) in downloads.iter().enumerate() {
        let packed = directory.path().join(format!("download-{index}"));
        fetch(&client, download, &packed).await?;
        let (download, target) = (download.clone(), directory.path().to_path_buf());
        tokio::task::spawn_blocking(move || unpack(&download, &packed, &target))
            .await
            .map_err(|error| failed("unpacking did not finish", error))?
            .map_err(|error| failed("a download cannot be unpacked", error))?;
    }
    Ok(directory)
}

/// Writes the download to `path` and requires its pinned size and digest.
async fn fetch(
    client: &reqwest::Client,
    download: &SandboxDownload,
    path: &Path,
) -> Result<(), CliError> {
    let url = checked_url(&download.url)
        .map_err(|_refused| failed("a download", "its address is not HTTPS"))?;
    let name = url
        .path_segments()
        .and_then(Iterator::last)
        .unwrap_or("a file")
        .to_owned();
    let what = format!("{name} cannot be downloaded");
    let stalled = |_elapsed| failed(&what, "the transfer stands still");
    let mut response = tokio::time::timeout(STALL_TIMEOUT, client.get(url).send())
        .await
        .map_err(stalled)?
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| failed(&what, error.without_url()))?;
    let mut file = File::create(path).map_err(|error| failed(&what, error))?;
    let mut hash = Sha256::new();
    let mut received = 0_u64;
    loop {
        let chunk = tokio::time::timeout(STALL_TIMEOUT, response.chunk())
            .await
            .map_err(stalled)?
            .map_err(|error| failed(&what, error.without_url()))?;
        let Some(chunk) = chunk else {
            break;
        };
        received += chunk.len() as u64;
        if received > download.bytes {
            return Err(failed(&what, "it is larger than the released file"));
        }
        hash.update(&chunk);
        file.write_all(&chunk)
            .map_err(|error| failed(&what, error))?;
    }
    let found = hash
        .finalize()
        .iter()
        .fold(String::new(), |mut text, byte| {
            use std::fmt::Write as _;
            // Writing into a `String` cannot fail.
            let _ = write!(text, "{byte:02x}");
            text
        });
    if received != download.bytes || found != download.sha256 {
        return Err(failed(&what, "it is not the released file"));
    }
    Ok(())
}

/// Puts the files of `download`, read from `packed`, into `directory` under the
/// daemon's names. The daemon checks their digests.
fn unpack(download: &SandboxDownload, packed: &Path, directory: &Path) -> io::Result<()> {
    let unsupported = || io::Error::other("this CLI is older than the daemon");
    let plain_name = |file: &SandboxFile| {
        // A name is one component of the directory, whatever the daemon sent.
        Path::new(&file.name)
            .file_name()
            .filter(|name| *name == file.name.as_str())
            .map(|name| directory.join(name))
            .ok_or_else(|| io::Error::other("the daemon named a file outside the directory"))
    };
    match (download.packing, download.files.as_slice()) {
        (SandboxPacking::Plain, [file]) => fs::rename(packed, plain_name(file)?),
        (SandboxPacking::Zstd, [file]) => {
            let mut input = ruzstd::decoding::StreamingDecoder::new(File::open(packed)?)
                .map_err(io::Error::other)?;
            write_capped(&mut input, &plain_name(file)?, file.bytes)?;
            fs::remove_file(packed)
        }
        (SandboxPacking::TarGzip, files) => {
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(File::open(packed)?));
            let mut found = 0;
            for entry in archive.entries()? {
                let mut entry = entry?;
                let path: PathBuf = entry.path()?.into_owned();
                let wanted = files.iter().find(|file| {
                    file.member
                        .as_deref()
                        .is_some_and(|member| path == Path::new(member))
                });
                if let Some(file) = wanted {
                    write_capped(&mut entry, &plain_name(file)?, file.bytes)?;
                    found += 1;
                }
            }
            if found != files.len() {
                return Err(io::Error::other("the archive lacks a file"));
            }
            fs::remove_file(packed)
        }
        _ => Err(unsupported()),
    }
}

/// Writes at most `bytes` of `input` to `path`; a longer input is an error.
fn write_capped(input: &mut impl Read, path: &Path, bytes: u64) -> io::Result<()> {
    let mut output = File::create(path)?;
    let copied = io::copy(&mut input.take(bytes), &mut output)?;
    if copied == bytes && input.read(&mut [0])? == 0 {
        return Ok(());
    }
    Err(io::Error::other("an unpacked file has another size"))
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;
