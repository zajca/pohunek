//! The Claude subscription handover.
//!
//! Before a machine boots, the supervisor runs the owner's own `claude`
//! program against a temporary loopback listener with a random path. The
//! program sends its subscription credential in the `Authorization: Bearer`
//! header of its first request, the listener answers with a canned response
//! and the credential is passed to the jailed login proxy. No file of the
//! owner's Claude home is read by Pohunek.
//!
//! Every handover holds an exclusive lock beside the login file and the whole
//! handover, including the wait for the lock, shares one 30 second deadline.

// Rust guideline compliant 2026-12-25

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{SigSet, Signal};

use crate::login::SandboxSecret;
use crate::plan::{ClaudeHandover, LoginUse};

/// Most a handover may take, including its wait for the lock.
pub(super) const HANDOVER_DEADLINE: Duration = Duration::from_secs(30);
/// Pause between two looks for the lock, the child or its connection.
const POLL: Duration = Duration::from_millis(5);
/// Longest the child has to finish after it was answered, before it is killed.
const CHILD_EXIT_GRACE: Duration = Duration::from_secs(2);
/// Arguments that keep the owner's settings, tools, MCP servers and saved
/// sessions out of the handover child.
const CHILD_ARGS: &[&str] = &[
    "-p",
    "--setting-sources=",
    "--strict-mcp-config",
    "--no-session-persistence",
    "--tools=",
    "hi",
];
/// Environment values that keep the child off owner traffic and updates.
const CHILD_ENV: &[(&str, &str)] = &[
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("DISABLE_UPDATES", "1"),
];
/// Complete streamed answer of the handover listener.
const HANDOVER_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_pohunek_handover\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);
/// Longest request head the listener reads.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
/// Bytes of random path prefix, written as twice as many hexadecimal digits.
const PATH_PREFIX_BYTES: usize = 16;
/// Mode of the lock file beside the login file.
const LOCK_FILE_MODE: u32 = 0o600;
/// What the owner is told when a handover cannot produce a credential.
pub(super) const HANDOVER_REMEDY: &str = "run `claude` on this computer and sign in";
/// Name of the random device.
const RANDOM_DEVICE: &str = "/dev/urandom";

/// Why a handover did not produce a fresh credential.
#[derive(Debug, thiserror::Error)]
pub(super) enum HandoverError {
    /// The plan carries no handover for the login.
    #[error("the login has no Claude handover")]
    Missing,
    /// Another handover kept the lock past the shared deadline.
    #[error("timed out after {HANDOVER_DEADLINE:?} waiting for the Claude login lock")]
    LockTimeout,
    /// The whole handover ended before a credential arrived.
    #[error("claude did not hand over a subscription token within the 30s handover wait")]
    Timeout,
    /// The child named an API key instead of the subscription sign-in.
    #[error("{0}")]
    NotSubscription(&'static str),
    /// The child ended before sending a credential.
    #[error("claude ended before signing in: {0}")]
    ChildEnded(String),
    /// The program could not be started or the listener failed.
    #[error("the Claude handover failed: {0}")]
    Failed(String),
}

/// Holds the exclusive lock beside the login file until dropped.
struct Lock {
    _file: File,
}

/// Runs one handover for `login` under its lock and shared deadline.
///
/// # Errors
///
/// Returns why no fresh subscription credential arrived in time.
pub(super) fn acquire(login: &LoginUse) -> Result<SandboxSecret, HandoverError> {
    acquire_within(login, HANDOVER_DEADLINE)
}

/// Runs one handover with an explicit total budget, counted from before the
/// lock wait.
fn acquire_within(login: &LoginUse, budget: Duration) -> Result<SandboxSecret, HandoverError> {
    let handover = login.handover.as_ref().ok_or(HandoverError::Missing)?;
    let deadline = Instant::now() + budget;
    let _lock = lock(login, deadline)?;
    run(handover, deadline)
}

/// Takes the exclusive lock beside the login file, waiting at most until
/// `deadline`.
fn lock(login: &LoginUse, deadline: Instant) -> Result<Lock, HandoverError> {
    let path = lock_path(login)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(LOCK_FILE_MODE)
        .open(&path)
        .map_err(|error| HandoverError::Failed(format!("{}: {error}", path.display())))?;
    loop {
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(Lock { _file: file }),
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => {
                if Instant::now() >= deadline {
                    return Err(HandoverError::LockTimeout);
                }
                thread::sleep(POLL);
            }
            Err(error) => {
                return Err(HandoverError::Failed(format!(
                    "{}: {error}",
                    path.display()
                )))
            }
        }
    }
}

/// The lock file of a login, beside the login file.
fn lock_path(login: &LoginUse) -> Result<PathBuf, HandoverError> {
    let directory = login.path.parent().ok_or_else(|| {
        HandoverError::Failed(format!("{} has no directory", login.path.display()))
    })?;
    let name = login
        .path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| HandoverError::Failed(format!("{} has no name", login.path.display())))?;
    Ok(directory.join(format!(".{name}.lock")))
}

/// Runs the owner's `claude` against a loopback listener with a random path
/// until it hands over its bearer token or the deadline passes.
fn run(handover: &ClaudeHandover, deadline: Instant) -> Result<SandboxSecret, HandoverError> {
    if Instant::now() >= deadline {
        return Err(HandoverError::Timeout);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|error| HandoverError::Failed(format!("the handover listener failed: {error}")))?;
    let address = listener
        .local_addr()
        .map_err(|error| HandoverError::Failed(format!("the listener address failed: {error}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| HandoverError::Failed(format!("the listener setup failed: {error}")))?;
    let prefix = random_prefix().map_err(|error| {
        HandoverError::Failed(format!("the random handover path failed: {error}"))
    })?;
    let base_url = format!("http://{address}/{prefix}");
    let private_dir = tempfile::Builder::new()
        .prefix("pohunek-handover-")
        .tempdir()
        .map_err(|error| {
            HandoverError::Failed(format!("the private handover directory failed: {error}"))
        })?;
    let mut child = spawn(handover, &base_url, private_dir.path())?;
    let outcome = capture(&listener, &mut child, &prefix, deadline);
    if outcome.is_ok() {
        leave_gracefully(&mut child, deadline);
    }
    let _ = child.kill();
    let _ = child.wait();
    outcome
}

/// Spawns the program with the minimal environment, no standard streams, an
/// empty private working directory and without the signals the supervisor
/// holds back.
fn spawn(
    handover: &ClaudeHandover,
    base_url: &str,
    directory: &Path,
) -> Result<Child, HandoverError> {
    let mut command = Command::new(&handover.program);
    command
        .args(CHILD_ARGS)
        .current_dir(directory)
        .env_clear()
        .env("HOME", &handover.home)
        .env("PATH", &handover.path)
        .env("ANTHROPIC_BASE_URL", base_url);
    for (name, value) in CHILD_ENV {
        command.env(name, value);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(config_dir) = &handover.config_dir {
        command.env("CLAUDE_CONFIG_DIR", config_dir);
    }
    // The child would inherit the signals the supervisor blocked, so it is
    // spawned from a short-lived thread that holds them unblocked.
    let spawned = thread::spawn(move || {
        let mut signals = SigSet::empty();
        for signal in [
            Signal::SIGWINCH,
            Signal::SIGTERM,
            Signal::SIGINT,
            Signal::SIGHUP,
        ] {
            signals.add(signal);
        }
        let unblocked = signals.thread_unblock().is_ok();
        let child = if unblocked {
            command.spawn()
        } else {
            Err(io::Error::other(
                "the child's signal mask could not be restored",
            ))
        };
        let _ = signals.thread_block();
        child
    });
    let child = spawned
        .join()
        .map_err(|_panic| HandoverError::Failed("the spawn thread panicked".to_owned()))?;
    child.map_err(|error| HandoverError::Failed(format!("{}: {error}", handover.program.display())))
}

/// Accepts requests until a bearer token arrives, an API key is refused or
/// the deadline passes.
fn capture(
    listener: &TcpListener,
    child: &mut Child,
    prefix: &str,
    deadline: Instant,
) -> Result<SandboxSecret, HandoverError> {
    loop {
        if let Some(secret) = accept_request(listener, prefix, deadline)? {
            return Ok(secret);
        }
        if let Some(status) = child.try_wait().map_err(|error| {
            HandoverError::Failed(format!("claude could not be watched: {error}"))
        })? {
            return Err(HandoverError::ChildEnded(status.to_string()));
        }
        if Instant::now() >= deadline {
            return Err(HandoverError::Timeout);
        }
        thread::sleep(POLL);
    }
}

/// Waits a bounded grace period for the answered child to exit by itself.
fn leave_gracefully(child: &mut Child, deadline: Instant) {
    let grace_end = (Instant::now() + CHILD_EXIT_GRACE).min(deadline);
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        let now = Instant::now();
        if now >= grace_end {
            return;
        }
        thread::sleep(POLL.min(grace_end - now));
    }
}

/// Reads one request from a pending connection in the listener, if any.
fn accept_request(
    listener: &TcpListener,
    prefix: &str,
    deadline: Instant,
) -> Result<Option<SandboxSecret>, HandoverError> {
    let (mut stream, _address) = match listener.accept() {
        Ok(connection) => connection,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => {
            return Err(HandoverError::Failed(format!(
                "the handover listener accept failed: {error}"
            )))
        }
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HandoverError::Timeout);
    }
    stream
        .set_read_timeout(Some(remaining))
        .and_then(|()| stream.set_write_timeout(Some(remaining)))
        .map_err(|error| HandoverError::Failed(format!("the connection setup failed: {error}")))?;
    let head = read_head(&mut stream)?;
    let Some(inspection) = inspect(&head, prefix) else {
        let _ = respond(
            &mut stream,
            404,
            "Not Found",
            "application/json",
            "not found\n",
        );
        return Ok(None);
    };
    match inspection {
        Inspection::Bearer(secret) => {
            let _ = respond(&mut stream, 200, "OK", "text/event-stream", HANDOVER_SSE);
            Ok(Some(secret))
        }
        Inspection::ApiKey | Inspection::Refused => Err(HandoverError::NotSubscription(
            "not signed in with the subscription",
        )),
    }
}

/// What the first request of `claude` said about its sign-in.
enum Inspection {
    Bearer(SandboxSecret),
    ApiKey,
    Refused,
}

/// Reads a request head up to its empty line.
fn read_head(stream: &mut TcpStream) -> Result<Vec<u8>, HandoverError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) {
                HandoverError::Timeout
            } else {
                HandoverError::Failed(format!("the handover request failed: {error}"))
            }
        })?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n")
            || buffer.len() >= MAX_REQUEST_BYTES
        {
            break;
        }
    }
    Ok(buffer)
}

/// Reads the credential header of a request head that targets the random
/// handover path and its Messages route.
fn inspect(head: &[u8], prefix: &str) -> Option<Inspection> {
    let end = head
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map_or(head.len(), |position| position + 4);
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    request.parse(&head[..end]).ok()?;
    if request.method != Some("POST") {
        return None;
    }
    let target = request.path?;
    let rest = target
        .strip_prefix('/')
        .and_then(|path| path.strip_prefix(prefix))?;
    if rest != "/v1/messages" && !rest.starts_with("/v1/messages?") {
        return None;
    }
    let mut bearer = None;
    let mut api_key = false;
    for header in request.headers.iter() {
        if header.name.eq_ignore_ascii_case("x-api-key") {
            api_key = true;
        } else if header.name.eq_ignore_ascii_case("authorization") {
            let Ok(value) = std::str::from_utf8(header.value) else {
                return Some(Inspection::Refused);
            };
            if let Some(token) = value.strip_prefix("Bearer ") {
                bearer = Some(token.trim());
            } else {
                return Some(Inspection::Refused);
            }
        }
    }
    if api_key && bearer.is_none() {
        return Some(Inspection::ApiKey);
    }
    match bearer {
        Some(token) => match SandboxSecret::new(token.to_owned()) {
            Ok(secret) => Some(Inspection::Bearer(secret)),
            Err(_) => Some(Inspection::Refused),
        },
        None => Some(Inspection::Refused),
    }
}

/// Answers the request with a small fixed response.
fn respond(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

/// Random hexadecimal bytes for the unguessable listener path.
fn random_prefix() -> io::Result<String> {
    use std::fmt::Write as _;
    let mut bytes = [0u8; PATH_PREFIX_BYTES];
    File::open(Path::new(RANDOM_DEVICE))?.read_exact(&mut bytes)?;
    let mut prefix = String::with_capacity(PATH_PREFIX_BYTES * 2);
    for byte in bytes {
        let _ = write!(prefix, "{byte:02x}");
    }
    Ok(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::login::{Protocol, Source};
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    const SUBSCRIPTION_SECRET: &str = "sk-ant-subscription-0123456789";

    fn fake_claude(dir: &Path, name: &str, body: &str) -> ClaudeHandover {
        let program = dir.join(name);
        let script = format!("#!/usr/bin/env python3\n{body}\n");
        fs::write(&program, script).expect("write fake claude");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))
            .expect("make fake claude executable");
        ClaudeHandover {
            program,
            home: dir.to_path_buf(),
            config_dir: None,
            path: "/usr/bin:/bin".to_owned(),
        }
    }

    fn login(dir: &Path, handover: ClaudeHandover) -> LoginUse {
        LoginUse {
            path: dir.join("login.json"),
            id: "login-1".to_owned(),
            source: Source::ClaudeSubscription,
            protocol: Protocol::Anthropic,
            origin: "https://api.anthropic.com:443".to_owned(),
            base_path: String::new(),
            addresses: Vec::new(),
            handover: Some(handover),
        }
    }

    fn waiting_body(marker: &Path, seconds: f64, header: &str) -> String {
        format!(
            "import os, pathlib, time, urllib.request\n\
             pathlib.Path({marker:?}).write_text('started')\n\
             time.sleep({seconds})\n\
             base = os.environ['ANTHROPIC_BASE_URL']\n\
             request = urllib.request.Request(base + '/v1/messages?beta=true', data=b'{{}}', headers={{{header}}}, method='POST')\n\
             try: urllib.request.urlopen(request, timeout=10).read()\n\
             except Exception: pass",
            marker = marker.to_string_lossy(),
            header = header,
        )
    }

    #[test]
    fn handover_captures_the_bearer_token_and_answers_canned() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let body = format!(
            "import os, urllib.request\n\
             base = os.environ['ANTHROPIC_BASE_URL']\n\
             request = urllib.request.Request(base + '/v1/messages?beta=true', data=b'{{}}', headers={{'authorization': 'Bearer {SUBSCRIPTION_SECRET}', 'content-type': 'application/json'}}, method='POST')\n\
             answer = urllib.request.urlopen(request, timeout=10)\n\
             assert answer.status == 200\n\
             answer.read()"
        );
        let handover = fake_claude(temp.path(), "claude", &body);
        let secret = acquire(&login(temp.path(), handover)).expect("handover");
        assert_eq!(secret.expose_secret(), SUBSCRIPTION_SECRET);
    }

    #[test]
    fn handover_accepts_only_the_prefixed_post_messages_path() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let body = format!(
            "import os, urllib.error, urllib.request\n\
             base = os.environ['ANTHROPIC_BASE_URL']\n\
             headers = {{'authorization': 'Bearer {SUBSCRIPTION_SECRET}', 'content-type': 'application/json'}}\n\
             wrong_path = urllib.request.Request(base + '/v1/models', data=b'{{}}', headers=headers, method='POST')\n\
             try: urllib.request.urlopen(wrong_path, timeout=10)\n\
             except urllib.error.HTTPError as error: assert error.code == 404, error.code\n\
             else: raise SystemExit('wrong path was answered')\n\
             wrong_method = urllib.request.Request(base + '/v1/messages?beta=true', headers=headers, method='GET')\n\
             try: urllib.request.urlopen(wrong_method, timeout=10)\n\
             except urllib.error.HTTPError as error: assert error.code == 404, error.code\n\
             else: raise SystemExit('wrong method was answered')\n\
             right = urllib.request.Request(base + '/v1/messages?beta=true', data=b'{{}}', headers=headers, method='POST')\n\
             answer = urllib.request.urlopen(right, timeout=10)\n\
             assert answer.status == 200\n\
             answer.read()"
        );
        let handover = fake_claude(temp.path(), "claude", &body);
        let secret = acquire(&login(temp.path(), handover)).expect("handover");
        assert_eq!(secret.expose_secret(), SUBSCRIPTION_SECRET);
    }

    #[test]
    fn handover_runs_the_child_without_owner_settings_in_a_private_directory() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let marker = temp.path().join("invocation.json");
        let body = format!(
            "import json, os, sys, urllib.request\n\
             record = {{'args': sys.argv[1:], 'env': dict(os.environ), 'cwd': os.getcwd(), 'entries': os.listdir('.')}}\n\
             open({marker:?}, 'w').write(json.dumps(record))\n\
             base = os.environ['ANTHROPIC_BASE_URL']\n\
             request = urllib.request.Request(base + '/v1/messages?beta=true', data=b'{{}}', headers={{'authorization': 'Bearer {SUBSCRIPTION_SECRET}'}}, method='POST')\n\
             answer = urllib.request.urlopen(request, timeout=10)\n\
             assert answer.status == 200\n\
             answer.read()",
            marker = marker.to_string_lossy(),
        );
        let handover = fake_claude(temp.path(), "claude", &body);
        let home = handover.home.clone();
        let project = temp.path().to_path_buf();
        acquire(&login(temp.path(), handover)).expect("handover");
        let recorded: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&marker).expect("invocation record"))
                .expect("invocation json");
        let args = recorded["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|value| value.as_str().expect("arg string"))
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "-p",
                "--setting-sources=",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--tools=",
                "hi"
            ]
        );
        let env = recorded["env"].as_object().expect("env object");
        // Python's locale coercion adds LC_CTYPE at startup; it is not inherited.
        let mut names = env
            .keys()
            .filter(|name| name.as_str() != "LC_CTYPE")
            .map(String::as_str)
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "ANTHROPIC_BASE_URL",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                "DISABLE_UPDATES",
                "HOME",
                "PATH"
            ]
        );
        assert_eq!(env["HOME"], home.to_string_lossy().as_ref());
        assert_eq!(env["PATH"], "/usr/bin:/bin");
        assert_eq!(env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"], "1");
        assert_eq!(env["DISABLE_UPDATES"], "1");
        let cwd = recorded["cwd"].as_str().expect("cwd");
        assert_ne!(cwd, home.to_string_lossy());
        assert_ne!(cwd, project.to_string_lossy());
        assert_eq!(
            recorded["entries"].as_array().expect("entries"),
            &Vec::<serde_json::Value>::new()
        );
    }

    #[test]
    fn handover_answers_a_complete_stream_and_lets_the_child_exit() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let marker = temp.path().join("exited");
        let body = format!(
            "import os, pathlib, time, urllib.request\n\
             base = os.environ['ANTHROPIC_BASE_URL']\n\
             request = urllib.request.Request(base + '/v1/messages?beta=true', data=b'{{}}', headers={{'authorization': 'Bearer {SUBSCRIPTION_SECRET}'}}, method='POST')\n\
             answer = urllib.request.urlopen(request, timeout=10)\n\
             stream = answer.read().decode()\n\
             assert 'event: message_start' in stream, stream\n\
             assert 'event: message_stop' in stream, stream\n\
             time.sleep(0.1)\n\
             pathlib.Path({marker:?}).write_text('exited')",
            marker = marker.to_string_lossy(),
        );
        let handover = fake_claude(temp.path(), "claude", &body);
        let secret = acquire(&login(temp.path(), handover)).expect("handover");
        assert_eq!(secret.expose_secret(), SUBSCRIPTION_SECRET);
        assert!(marker.exists(), "the child was killed before it ended");
    }

    #[test]
    fn handover_refuses_an_api_key_as_not_signed_in() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let body = "import os, urllib.request\n\
            base = os.environ['ANTHROPIC_BASE_URL']\n\
            request = urllib.request.Request(base + '/v1/messages?beta=true', data=b'{}', headers={'x-api-key': 'sk-ant-api03-0123456789'}, method='POST')\n\
            try: urllib.request.urlopen(request, timeout=10).read()\n\
            except Exception: pass";
        let handover = fake_claude(temp.path(), "claude", body);
        let error = acquire(&login(temp.path(), handover)).expect_err("api key refused");
        assert_eq!(error.to_string(), "not signed in with the subscription");
    }

    #[test]
    fn handover_kills_a_hanging_child_at_the_deadline() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let handover = fake_claude(temp.path(), "claude", "import time\ntime.sleep(60)");
        let started = Instant::now();
        let error = acquire_within(&login(temp.path(), handover), Duration::from_millis(250))
            .expect_err("hanging handover");
        assert!(matches!(error, HandoverError::Timeout), "{error:?}");
        // timing-allowed: #2949 the handover child sleeps for 60 s; the deadline has to return long before it
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn concurrent_handovers_serialize_on_the_lock_file() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let marker = temp.path().join("first-started");
        let body = waiting_body(
            &marker,
            0.3,
            &format!("'authorization': 'Bearer {SUBSCRIPTION_SECRET}'"),
        );
        let handover = fake_claude(temp.path(), "claude", &body);
        let login = login(temp.path(), handover);
        let first_login = login.clone();
        let first = thread::spawn(move || acquire(&first_login));
        pohunek_test_support::wait::poll_until("the first handover to start", || {
            marker.exists().then_some(())
        });
        let blocked = acquire_within(&login, Duration::from_millis(100)).expect_err("lock is held");
        assert!(matches!(blocked, HandoverError::LockTimeout), "{blocked:?}");
        assert!(
            blocked
                .to_string()
                .contains("waiting for the Claude login lock"),
            "{blocked}"
        );
        let first = first.join().expect("first thread");
        assert_eq!(
            first.expect("first handover").expose_secret(),
            SUBSCRIPTION_SECRET
        );
        let lock = temp.path().join(".login.lock");
        let metadata = fs::metadata(&lock).expect("lock file");
        assert_eq!(metadata.permissions().mode() & 0o777, LOCK_FILE_MODE);
    }
}
