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
use crate::login::upstream::{Config, Upstream};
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
        validate_config(login, &config)?;
        let options = Options {
            leak_check: true,
            no_key: false,
        };
        return Ok((RoleInit { config, options }, Some(secret)));
    }
    let config = Config::from_login(&file)
        .map_err(|error| io_error(&login.path, io::Error::other(error.to_string())))?;
    validate_config(login, &config)?;
    let options = Options {
        leak_check: file.secret.is_some(),
        no_key: file.secret.is_none(),
    };
    let secret = file.secret;
    Ok((RoleInit { config, options }, secret))
}

/// Refuses a login configuration the proxy role could not serve, before the
/// machine is booted or the launch is confirmed.
fn validate_config(login: &LoginUse, config: &Config) -> Result<(), SandboxError> {
    Upstream::new(config).map(|_upstream| ()).map_err(|error| {
        io_error(
            &login.path,
            io::Error::new(io::ErrorKind::InvalidData, error),
        )
    })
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
    control: Option<JoinHandle<()>>,
    state: Arc<Mutex<ControlState>>,
}

/// The control writer, whether the followed login is still present in its
/// file's current id, and the credential last sent over it.
struct ControlState {
    writer: UnixStream,
    present: bool,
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
        self.stop.store(true, Ordering::Release);
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = state.writer.shutdown(std::net::Shutdown::Both);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.control.take() {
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
        present: true,
        last_secret: initial_secret,
    }));
    let watcher_state = Arc::clone(&state);
    let watcher_login = login.clone();
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            thread::sleep(POLL_INTERVAL);
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            let mut state = watcher_state.lock().unwrap_or_else(PoisonError::into_inner);
            if watch_login_file(&watcher_login, &mut state).is_err() {
                break;
            }
        }
    });
    let control_state = Arc::clone(&state);
    let control_stop = Arc::clone(&stop);
    let control = thread::spawn(move || {
        watch_control(&login, &control_state, reader, &control_stop);
    });
    Ok(LoginWatcher {
        stop,
        handle: Some(handle),
        control: Some(control),
        state,
    })
}

/// Sends what the login file changed to the proxy, following the file by the
/// id the session was started with and revoking it once it disappears.
fn watch_login_file(login: &LoginUse, state: &mut ControlState) -> io::Result<()> {
    let Some(file) = current_login(login) else {
        if state.present || state.last_secret.is_some() {
            send_command(&state.writer, &RoleCommand::DropToken)?;
        }
        state.present = false;
        state.last_secret = None;
        return Ok(());
    };
    // A revocation is final for this session's login id; only a new login
    // file id, and therefore a new session, starts it again.
    if !state.present || login.source == LoginSource::ClaudeSubscription {
        return Ok(());
    }
    if file.secret == state.last_secret {
        return Ok(());
    }
    if let Some(secret) = file.secret {
        send_command(&state.writer, &RoleCommand::SetToken(secret.clone()))?;
        state.last_secret = Some(secret);
    } else {
        send_command(&state.writer, &RoleCommand::DropToken)?;
        state.present = false;
        state.last_secret = None;
    }
    Ok(())
}

/// Reads the proxy's control stream, answers subscription renewals and reports
/// an unexpected proxy exit.
fn watch_control(
    login: &LoginUse,
    state: &Arc<Mutex<ControlState>>,
    reader: UnixStream,
    stop: &Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(reader);
    loop {
        let Ok(Some(line)) = read_request_line(&mut reader) else {
            if !stop.load(Ordering::Acquire) {
                report_proxy_exit();
            }
            return;
        };
        if login.source != LoginSource::ClaudeSubscription {
            continue;
        }
        let Ok(RoleRequest::Renew) = serde_json::from_str::<RoleRequest>(&line) else {
            if !stop.load(Ordering::Acquire) {
                report_proxy_exit();
            }
            return;
        };
        let outcome = super::handover::acquire(login);
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        if apply_renewal(login, &mut state, outcome).is_err() {
            if !stop.load(Ordering::Acquire) {
                report_proxy_exit();
            }
            return;
        }
    }
}

/// Reports a login proxy that ended while the session still runs.
fn report_proxy_exit() {
    let _ = io::stderr().write_fmt(format_args!(
        "the sandbox's login proxy ended unexpectedly\r\n"
    ));
}

/// Answers one subscription renewal, refusing to restore a login that was
/// already revoked or whose file no longer carries the followed id.
fn apply_renewal(
    login: &LoginUse,
    state: &mut ControlState,
    outcome: Result<SandboxSecret, super::handover::HandoverError>,
) -> io::Result<()> {
    match outcome {
        Ok(secret) => {
            if !state.present {
                state.last_secret = None;
                return Ok(());
            }
            if current_login(login).is_none() {
                send_command(&state.writer, &RoleCommand::DropToken)?;
                state.present = false;
                state.last_secret = None;
                return Ok(());
            }
            send_command(&state.writer, &RoleCommand::SetToken(secret.clone()))?;
            state.last_secret = Some(secret);
            Ok(())
        }
        Err(_error) => send_command(&state.writer, &RoleCommand::RenewalFailed),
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

fn current_login(login: &LoginUse) -> Option<LoginFile> {
    read_login(login).ok().filter(|file| file.id == login.id)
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

    fn gateway_login_without_key(id: &str) -> LoginFile {
        let mut file = api_key_login(id, "placeholder");
        file.source = crate::login::Source::Gateway;
        file.origin = "http://10.20.0.5:4000".to_string();
        file.secret = None;
        file
    }

    fn subscription_login(id: &str) -> LoginFile {
        let mut file = api_key_login(id, "placeholder");
        file.source = crate::login::Source::ClaudeSubscription;
        file.protocol = crate::login::Protocol::Anthropic;
        file.origin = "https://api.anthropic.com".to_string();
        file.secret = None;
        file
    }

    fn login_use(
        path: PathBuf,
        id: &str,
        source: LoginSource,
        protocol: crate::login::Protocol,
        origin: &str,
    ) -> LoginUse {
        LoginUse {
            path,
            id: id.to_string(),
            source,
            protocol,
            origin: origin.to_string(),
            base_path: String::new(),
            addresses: Vec::new(),
            handover: None,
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

    #[test]
    fn init_from_file_accepts_gateway_login_without_key() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let path = dir.path().join("login.json");
        let file = gateway_login_without_key("login-1");
        store::write(dir.path(), &file).unwrap();
        let login = login_use(
            path,
            "login-1",
            LoginSource::Gateway,
            crate::login::Protocol::Responses,
            "http://10.20.0.5:4000",
        );
        let (init, secret) = init_from_file(&login).unwrap();
        assert!(secret.is_none());
        assert!(init.options.no_key);
        assert!(!init.options.leak_check);
        assert!(init.config.grant.credential.is_none());
    }

    #[test]
    fn bad_login_config_fails_before_confirm_launch() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let path = dir.path().join("login.json");
        let mut file = api_key_login("login-1", "secret-1");
        file.origin = "http://api.openai.com".to_string();
        store::write(dir.path(), &file).unwrap();
        let login = login_use(
            path,
            "login-1",
            LoginSource::ApiKey,
            crate::login::Protocol::Responses,
            "http://api.openai.com",
        );
        init_from_file(&login).unwrap_err();
    }

    #[test]
    fn watcher_follows_login_file_by_id_not_secret() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let path = dir.path().join("login.json");
        let file = api_key_login("login-1", "secret-1");
        store::write(dir.path(), &file).unwrap();
        let login = login_use(
            path,
            "login-1",
            LoginSource::ApiKey,
            crate::login::Protocol::Responses,
            "https://api.openai.com",
        );
        let (observer, control) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(observer);
        let watcher = spawn_watcher(login, file.secret, control).expect("watcher");

        let replaced = api_key_login("login-2", "secret-1");
        store::write(dir.path(), &replaced).unwrap();
        let command = read_command(&mut reader);
        assert!(matches!(command, RoleCommand::DropToken));
        watcher.stop();
    }

    #[test]
    fn watcher_drops_no_key_gateway_when_login_file_is_removed() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let path = dir.path().join("login.json");
        let file = gateway_login_without_key("login-1");
        store::write(dir.path(), &file).unwrap();
        let login = login_use(
            path.clone(),
            "login-1",
            LoginSource::Gateway,
            crate::login::Protocol::Responses,
            "http://10.20.0.5:4000",
        );
        let (observer, control) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(observer);
        let watcher = spawn_watcher(login, None, control).expect("watcher");

        std::fs::remove_file(&path).unwrap();
        let command = read_command(&mut reader);
        assert!(matches!(command, RoleCommand::DropToken));
        watcher.stop();
    }

    #[test]
    fn stale_renewal_after_rm_does_not_restore_a_revoked_login() {
        let dir = pohunek_test_support::tempdir().unwrap();
        let path = dir.path().join("login.json");
        let file = subscription_login("login-1");
        store::write(dir.path(), &file).unwrap();
        let login = login_use(
            path.clone(),
            "login-1",
            LoginSource::ClaudeSubscription,
            crate::login::Protocol::Anthropic,
            "https://api.anthropic.com",
        );
        let (observer, writer) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut reader = std::io::BufReader::new(observer);
        let mut state = ControlState {
            writer,
            present: true,
            last_secret: Some(SandboxSecret::new("secret-1").unwrap()),
        };

        std::fs::remove_file(&path).unwrap();
        apply_renewal(
            &login,
            &mut state,
            Ok(SandboxSecret::new("secret-2").unwrap()),
        )
        .unwrap();
        let command = read_command(&mut reader);
        assert!(matches!(command, RoleCommand::DropToken));
        assert!(!state.present);

        apply_renewal(
            &login,
            &mut state,
            Ok(SandboxSecret::new("secret-3").unwrap()),
        )
        .unwrap();
        let mut line = String::new();
        let result = reader.read_line(&mut line);
        assert!(
            result.is_err() || line.is_empty(),
            "unexpected command: {line}"
        );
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
