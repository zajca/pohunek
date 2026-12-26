use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::artifact::io_error;
use crate::control::LoginUsage;
use crate::handoff;
use crate::jail::{Access, Jail, Mount, Network, Source};
use crate::login::serve::{Options, RoleCommand, RoleInit, RoleRequest};
use crate::login::store;
use crate::login::upstream::Config;
use crate::login::{LoginFile, SandboxSecret, Source as LoginSource};
use crate::plan::LoginUse;
use crate::SandboxError;

const PROGRAM: &str = "/pohunek-sandbox";
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The counters of the login proxy, in the instance's directory.
pub(super) const USAGE_RECORD: &str = "login.json";

/// Longest line of a usage report.
const MAX_USAGE_LINE_BYTES: u64 = 64;
/// Largest line of the proxy control requests.
const CONTROL_LINE_LIMIT: usize = 64 * 1024;

#[allow(
    clippy::unnecessary_wraps,
    reason = "the follow-up commit validates the jail paths before returning"
)]
pub(super) fn jail(supervisor: &Path, resolver: &Path) -> Result<Jail, SandboxError> {
    Ok(Jail {
        network: Network::Host,
        mounts: vec![
            Mount {
                source: Source::Path(supervisor.to_path_buf()),
                inside: supervisor.to_path_buf(),
                access: Access::ReadOnly,
            },
            Mount {
                source: Source::Path(resolver.to_path_buf()),
                inside: "/etc".into(),
                access: Access::ReadOnly,
            },
        ],
        program: PROGRAM.into(),
        args: vec!["login".into()],
        keep_open: None,
        env: Vec::new(),
    })
}

pub(super) fn init_from_file(
    login: &LoginUse,
) -> Result<(RoleInit, Option<SandboxSecret>), SandboxError> {
    let file = read_login(login)?;
    if file.id != login.id {
        return Err(io_error(
            &login.path,
            io::Error::new(
                io::ErrorKind::InvalidData,
                "login file id does not match the requested login",
            ),
        ));
    }
    if file.source == LoginSource::ClaudeSubscription {
        let secret =
            super::handover::acquire(login).map_err(|error| SandboxError::Unavailable {
                what: error.to_string(),
                remedy: super::handover::HANDOVER_REMEDY.to_owned(),
            })?;
        let config = Config::from_login_with_credential(&file, secret.clone())
            .map_err(|error| io_error(&login.path, io::Error::other(error.to_string())))?;
        let options = Options {
            leak_check: true,
            no_key: false,
        };
        return Ok((RoleInit { config, options }, Some(secret)));
    }
    let config = Config::from_login(&file)
        .map_err(|error| io_error(&login.path, io::Error::other(error.to_string())))?;
    let options = Options {
        leak_check: file.secret.is_some(),
        no_key: file.secret.is_none(),
    };
    let secret = file.secret;
    Ok((RoleInit { config, options }, secret))
}

pub(super) fn hand_over(
    handover: &UnixStream,
    listener: &UnixListener,
    child_control: &UnixStream,
) -> io::Result<()> {
    handoff::send(handover, &[listener.as_fd(), child_control.as_fd()])
}

pub(super) fn write_init(control: &mut UnixStream, init: &RoleInit) -> io::Result<()> {
    let mut line = serde_json::to_string(init).map_err(io::Error::other)?;
    line.push('\n');
    control.write_all(line.as_bytes())?;
    control.flush()
}

pub(super) struct LoginWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    renew: Option<JoinHandle<()>>,
    state: Arc<Mutex<ControlState>>,
}

/// The control writer and the credential last sent over it.
struct ControlState {
    writer: UnixStream,
    last_secret: Option<SandboxSecret>,
}

/// The thread that keeps the counters of one login proxy.
#[derive(Debug)]
pub(super) struct UsageKeeper {
    done: Receiver<()>,
}

impl UsageKeeper {
    /// Waits for the last report to be written.
    pub(super) fn finish(self) {
        // Counters that cannot be written in time are left as they are.
        let _ = self.done.recv_timeout(FINISH_DEADLINE);
    }
}

/// Longest time the last report may take after the proxy ended.
const FINISH_DEADLINE: Duration = Duration::from_secs(2);

/// Keeps what `reports` says in the file at `record` until the reports end.
///
/// The reports come from the proxy, which serves what a guest writes, so they
/// are taken as untrusted: a line is bounded, parsed strictly, and a line that
/// is not a pair of counters is ignored.
pub(super) fn keep_usage(reports: impl Read + Send + 'static, record: PathBuf) -> UsageKeeper {
    let (finished, done) = mpsc::channel();
    thread::spawn(move || {
        let mut reports = BufReader::new(reports);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut reports)
                .take(MAX_USAGE_LINE_BYTES)
                .read_until(b'\n', &mut line)
            {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Some(usage) = parse_usage(&line) else {
                continue;
            };
            let _ = super::write_json(&record, &usage);
        }
        let _ = finished.send(());
    });
    UsageKeeper { done }
}

/// The counters of one report line, or `None` when the line is not one.
fn parse_usage(line: &[u8]) -> Option<LoginUsage> {
    let text = std::str::from_utf8(line).ok()?.trim();
    let mut parts = text.split_whitespace();
    let requests = parts.next()?.parse().ok()?;
    let refused = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(LoginUsage { requests, refused })
}

impl LoginWatcher {
    pub(super) fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = state.writer.shutdown(std::net::Shutdown::Both);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.renew.take() {
            let _ = handle.join();
        }
    }
}

pub(super) fn spawn_watcher(
    login: LoginUse,
    initial_secret: Option<SandboxSecret>,
    control: UnixStream,
) -> io::Result<LoginWatcher> {
    let reader = control.try_clone()?;
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(ControlState {
        writer: control,
        last_secret: initial_secret,
    }));
    let watcher_state = Arc::clone(&state);
    let watcher_login = login.clone();
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            thread::sleep(POLL_INTERVAL);
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let mut state = watcher_state.lock().unwrap_or_else(PoisonError::into_inner);
            if watch_login_file(&watcher_login, &mut state).is_err() {
                break;
            }
        }
    });
    let renew = (login.source == LoginSource::ClaudeSubscription).then(|| {
        let renew_state = Arc::clone(&state);
        thread::spawn(move || watch_renewals(&login, &renew_state, reader))
    });
    Ok(LoginWatcher {
        stop,
        handle: Some(handle),
        renew,
        state,
    })
}

/// Sends what the login file changed to the proxy.
fn watch_login_file(login: &LoginUse, state: &mut ControlState) -> io::Result<()> {
    if login.source == LoginSource::ClaudeSubscription {
        let fresh = read_login(login).is_ok_and(|file| file.id == login.id);
        if !fresh && state.last_secret.is_some() {
            send_command(&state.writer, &RoleCommand::DropToken)?;
            state.last_secret = None;
        }
        return Ok(());
    }
    let current = read_current_secret(login);
    if current == state.last_secret {
        return Ok(());
    }
    if let Some(secret) = current {
        send_command(&state.writer, &RoleCommand::SetToken(secret.clone()))?;
        state.last_secret = Some(secret);
    } else {
        if state.last_secret.is_some() {
            send_command(&state.writer, &RoleCommand::DropToken)?;
        }
        state.last_secret = None;
    }
    Ok(())
}

/// Runs each renewal the proxy asks for and answers on the same control
/// stream.
fn watch_renewals(login: &LoginUse, state: &Arc<Mutex<ControlState>>, reader: UnixStream) {
    let mut reader = BufReader::new(reader);
    while let Ok(Some(line)) = read_request_line(&mut reader) {
        let Ok(RoleRequest::Renew) = serde_json::from_str::<RoleRequest>(&line) else {
            break;
        };
        let outcome = super::handover::acquire(login);
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        match outcome {
            Ok(secret) => {
                let command = RoleCommand::SetToken(secret.clone());
                if send_command(&state.writer, &command).is_err() {
                    break;
                }
                state.last_secret = Some(secret);
            }
            Err(_error) => {
                if send_command(&state.writer, &RoleCommand::RenewalFailed).is_err() {
                    break;
                }
            }
        }
    }
}

/// Reads one newline-terminated request line of at most `CONTROL_LINE_LIMIT`
/// bytes.
fn read_request_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        let (taken, ended) = match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => (position, true),
            None => (available.len(), false),
        };
        if line.len() + taken > CONTROL_LINE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control line is too long",
            ));
        }
        line.extend_from_slice(&available[..taken]);
        reader.consume(taken + usize::from(ended));
        if ended {
            break;
        }
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_utf8| io::Error::new(io::ErrorKind::InvalidData, "control line is not UTF-8"))
}

fn read_login(login: &LoginUse) -> Result<LoginFile, SandboxError> {
    let (dir, name) = login_parts(login)?;
    store::read(dir, name).map_err(|error| {
        io_error(
            &login.path,
            io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
        )
    })
}

fn login_parts(login: &LoginUse) -> Result<(&Path, &str), SandboxError> {
    let dir = login.path.parent().ok_or_else(|| {
        io_error(
            &login.path,
            io::Error::new(io::ErrorKind::InvalidInput, "login path has no parent"),
        )
    })?;
    let name = login
        .path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| {
            io_error(
                &login.path,
                io::Error::new(io::ErrorKind::InvalidInput, "login path has no file name"),
            )
        })?;
    Ok((dir, name))
}

fn read_current_secret(login: &LoginUse) -> Option<SandboxSecret> {
    let (dir, name) = login_parts(login).ok()?;
    let file = store::read(dir, name).ok()?;
    if file.id != login.id {
        return None;
    }
    file.secret
}

fn send_command(control: &UnixStream, command: &RoleCommand) -> io::Result<()> {
    let mut control = control;
    let mut line = serde_json::to_string(command).map_err(io::Error::other)?;
    line.push('\n');
    control.write_all(line.as_bytes())?;
    control.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_key_login(id: &str, secret: &str) -> LoginFile {
        LoginFile {
            format: 1,
            id: id.to_string(),
            name: "login".to_string(),
            source: crate::login::Source::ApiKey,
            protocol: crate::login::Protocol::Responses,
            origin: "https://api.openai.com".to_string(),
            base_path: String::new(),
            extra_paths: Vec::new(),
            addresses: Vec::new(),
            auth: crate::login::AuthHeader::Default,
            models: Vec::new(),
            secret: Some(SandboxSecret::new(secret).unwrap()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            acknowledgement: None,
            #[cfg(feature = "stand-in-origins")]
            test_origin: None,
            #[cfg(feature = "stand-in-origins")]
            test_ca: None,
        }
    }

    #[test]
    fn init_from_file_reads_matching_login_and_rejects_mismatch() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let path = dir.path().join("login.json");
        let file = api_key_login("login-1", "secret-1");
        store::write(dir.path(), &file).unwrap();

        let login = LoginUse {
            path: path.clone(),
            id: "login-1".to_string(),
            source: crate::login::Source::ApiKey,
            protocol: crate::login::Protocol::Responses,
            origin: "https://api.openai.com".to_string(),
            base_path: String::new(),
            addresses: Vec::new(),
            handover: None,
        };
        let (init, secret) = init_from_file(&login).unwrap();
        assert!(init.options.leak_check);
        assert!(!init.options.no_key);
        assert!(secret.is_some());

        let mismatch = LoginUse {
            path,
            id: "login-2".to_string(),
            source: crate::login::Source::ApiKey,
            protocol: crate::login::Protocol::Responses,
            origin: "https://api.openai.com".to_string(),
            base_path: String::new(),
            addresses: Vec::new(),
            handover: None,
        };
        let _error = init_from_file(&mismatch).unwrap_err();
    }

    #[test]
    fn watcher_sends_set_token_then_drop_token() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let path = dir.path().join("login.json");
        let file = api_key_login("login-1", "secret-1");
        store::write(dir.path(), &file).unwrap();

        let login = LoginUse {
            path: path.clone(),
            id: "login-1".to_string(),
            source: crate::login::Source::ApiKey,
            protocol: crate::login::Protocol::Responses,
            origin: "https://api.openai.com".to_string(),
            base_path: String::new(),
            addresses: Vec::new(),
            handover: None,
        };
        let (observer, control) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(observer);
        let watcher = spawn_watcher(login, file.secret, control).expect("watcher");

        let updated = api_key_login("login-1", "secret-2");
        store::write(dir.path(), &updated).unwrap();
        let command = read_command(&mut reader);
        assert!(matches!(command, RoleCommand::SetToken(_)));

        std::fs::remove_file(&path).unwrap();
        let command = read_command(&mut reader);
        assert!(matches!(command, RoleCommand::DropToken));

        watcher.stop();
    }

    fn read_command(reader: &mut impl std::io::BufRead) -> RoleCommand {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    /// The reports of the proxy are kept in the record, and a report that is
    /// not a pair of counters is ignored.
    #[test]
    fn the_reports_of_the_proxy_are_kept_in_the_record() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let record = dir.path().join("login.json");
        let reports: &[u8] = b"3 1\nnot a report\n7 2\n";

        let keeper = keep_usage(reports, record.clone());
        keeper.finish();

        let content = std::fs::read(&record).expect("the usage record");
        let usage: LoginUsage = serde_json::from_slice(&content).expect("the counters");
        assert_eq!(
            usage,
            LoginUsage {
                requests: 7,
                refused: 2
            }
        );
    }
}
