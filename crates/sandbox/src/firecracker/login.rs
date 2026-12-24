#![allow(
    dead_code,
    reason = "wired into the session paths by the follow-up commit"
)]

use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::artifact::io_error;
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
                inside: resolver.to_path_buf(),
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
        };
        let (init, secret) = init_from_file(&login).unwrap();
        assert!(init.options.leak_check);
        assert!(!init.options.no_key);
        assert!(secret.is_some());

        let mismatch = LoginUse {
            path,
            id: "login-2".to_string(),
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
}
