use std::io::{self, BufRead as _, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::artifact::io_error;
use crate::control::LoginUsage;
use crate::handoff;
use crate::jail::{Access, Jail, Mount, Network, Source};
use crate::login::serve::{Options, RoleCommand, RoleInit};
use crate::login::store;
use crate::login::upstream::Config;
use crate::login::{LoginFile, SandboxSecret};
use crate::plan::LoginUse;
use crate::SandboxError;

const PROGRAM: &str = "/pohunek-sandbox";
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The counters of the login proxy, in the instance's directory.
pub(super) const USAGE_RECORD: &str = "login.json";

/// Longest line of a usage report.
const MAX_USAGE_LINE_BYTES: u64 = 64;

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
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(super) fn spawn_watcher(
    login: LoginUse,
    initial_secret: Option<SandboxSecret>,
    control: UnixStream,
) -> LoginWatcher {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let mut last_secret = initial_secret;
        while !stop_flag.load(Ordering::Relaxed) {
            thread::sleep(POLL_INTERVAL);
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let current = read_current_secret(&login);
            match current {
                Some(secret) => {
                    if last_secret.as_ref() != Some(&secret) {
                        let mut writer = &control;
                        if send_command(&mut writer, &RoleCommand::SetToken(secret.clone()))
                            .is_err()
                        {
                            break;
                        }
                        last_secret = Some(secret);
                    }
                }
                None => {
                    if last_secret.is_some() {
                        let mut writer = &control;
                        if send_command(&mut writer, &RoleCommand::DropToken).is_err() {
                            break;
                        }
                        last_secret = None;
                    }
                }
            }
        }
    });
    LoginWatcher {
        stop,
        handle: Some(handle),
    }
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

fn send_command(control: &mut &UnixStream, command: &RoleCommand) -> io::Result<()> {
    let mut line = serde_json::to_string(command).map_err(io::Error::other)?;
    line.push('\n');
    (*control).write_all(line.as_bytes())?;
    (*control).flush()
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
        let dir = tempfile::tempdir().unwrap();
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
        };
        let _error = init_from_file(&mismatch).unwrap_err();
    }

    #[test]
    fn watcher_sends_set_token_then_drop_token() {
        let dir = tempfile::tempdir().unwrap();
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
        };
        let (observer, control) = UnixStream::pair().unwrap();
        observer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(observer);
        let watcher = spawn_watcher(login, file.secret, control);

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
        let dir = tempfile::tempdir().unwrap();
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
