//! `pohunek sandbox`: whether this computer can run sandboxed sessions, and
//! the one command that sets it up.
//!
//! The daemon names the files and checks each against its own pins. This
//! command fetches and unpacks them into a directory of its own, which it
//! removes afterwards.

// Rust guideline compliant 2026-12-22

use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Subcommand;
use protocol::{
    method, ErrorClass, ProtocolError, SandboxDownload, SandboxFile, SandboxPacking,
    SandboxSetupParams, SandboxSetupState, SandboxStatus, SANDBOX_UNAVAILABLE_CODE,
};
use sha2::{Digest as _, Sha256};

use crate::client::Client;
use crate::commands::plugin_index::{checked_url, redirect_policy};
use crate::commands::render_json;
use crate::error::CliError;
use crate::paths::Paths;

/// How long the server may take to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a download may stand still; the largest one has no deadline as a
/// whole, so a slow line still finishes.
const STALL_TIMEOUT: Duration = Duration::from_mins(1);
/// How long the daemon may take to check the files and the host.
const SETUP_RESPONSE_TIMEOUT: Duration = Duration::from_mins(15);
const MIB: u64 = 1024 * 1024;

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
    /// Download the sandbox files and check this computer, once.
    Setup {
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}

impl Action {
    pub(crate) fn wants_json(&self) -> bool {
        match self {
            Self::Status { json } | Self::Setup { json } => *json,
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
    let fetched = match status.state {
        SandboxSetupState::NotSetUp if !status.downloads.is_empty() => {
            if !json {
                let bytes: u64 = status.downloads.iter().map(|download| download.bytes).sum();
                eprintln!("Downloading {} MB.", bytes.div_ceil(MIB));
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

fn report(status: &SandboxStatus, json: bool) -> Result<ExitCode, CliError> {
    if json {
        print!("{}", render_json(status)?);
    } else if status.state == SandboxSetupState::Ready {
        println!(
            "The sandbox is ready (Firecracker {}).",
            status.version.as_deref().unwrap_or("of an unknown version")
        );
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
