//! The question about repository hook scripts: the scripts, one key, and the
//! answer sent to the daemon.
//!
//! Only a terminal of the daemon's host asks. The daemon refuses such a start
//! with `hook_answer_needed` before anything is made; the caller settles the
//! question here and repeats the same request.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::time::Duration;

use base64::Engine as _;
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use protocol::{
    method, ErrorClass, HookReview, HookReviewScript, ProjectAnswerHooksParams, ProtocolError,
    RepoHookScript, RepoHookState, HOOK_ANSWER_NEEDED_CODE,
};

use crate::client::Client;
use crate::commands::attach::RawTerminal;
use crate::error::CliError;
use crate::target::is_local_host;

/// How long the question waits for a key. A pseudo terminal nobody watches must
/// not hold a start for ever; past it the start goes on as one without a
/// terminal.
const KEY_LIMIT: Duration = Duration::from_secs(120);

/// Test seam (`test-util`): the [`KEY_LIMIT`] in milliseconds, so a scenario
/// does not wait two minutes.
#[cfg(any(test, feature = "test-util"))]
const KEY_LIMIT_ENV: &str = "POHUNEK_TEST_HOOK_KEY_LIMIT_MS";

/// Lines of a script shown before the rest is offered on `v`.
const SHOWN_LINES: usize = 10;

/// Characters of one line shown before the rest is offered on `v`.
const SHOWN_LINE_CHARS: usize = 200;

/// The bytes a raw terminal reads for Ctrl-C and Ctrl-D.
const CTRL_C: u8 = 3;
const CTRL_D: u8 = 4;

/// What the owner did at the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    Yes,
    No,
    /// Ctrl-C, Ctrl-D or the end of input.
    Cancelled,
    /// No key within the limit.
    Silent,
}

/// Whether this invocation can ask: a person is at its terminal and the daemon
/// is on this host.
pub(crate) fn can_ask(host: &str, json: bool) -> bool {
    !json && is_local_host(host) && at_terminal()
}

/// Whether both ends of a question are a terminal that this process is in the
/// foreground of. A background job, also one started by `timeout`, would be
/// stopped by the kernel when it changes the terminal.
pub(crate) fn at_terminal() -> bool {
    let stdin = io::stdin();
    stdin.is_terminal()
        && io::stderr().is_terminal()
        && nix::unistd::tcgetpgrp(&stdin).is_ok_and(|group| group == nix::unistd::getpgrp())
}

/// The scripts a refused start asks about.
pub(crate) fn asked(error: &ProtocolError) -> Option<&HookReview> {
    if error.code != HOOK_ANSWER_NEEDED_CODE {
        return None;
    }
    error.details.as_ref()?.hook_review.as_ref()
}

/// Asks about the scripts of `review`, records the answer and says whether the
/// repeated request asks again: after an allowing answer it does, after any
/// other it starts without the scripts. A start that requires `post-create`
/// has no start without them: declining ends it with nothing recorded.
///
/// # Errors
///
/// `hooks_question_cancelled` when the owner cancels, with `cancelled` as its
/// message, [`CliError::StartDeclined`] when the owner declines a required
/// script, and the errors of recording the answer.
pub(crate) async fn settle(
    client: &mut Client,
    review: &HookReview,
    cancelled: &str,
) -> Result<bool, CliError> {
    // Printed once, whatever the reply: the old head is reachable only
    // through the ref, and the repeated request does not report it.
    if let Some(backup) = &review.backup_ref {
        eprintln!(
            "The branch was reset to the remote; its previous head is kept as {}.",
            escaped(backup.as_bytes())
        );
    }
    let count = review.scripts.len();
    let (it, them) = if count == 1 {
        ("a script that", "it")
    } else {
        ("scripts that", "them")
    };
    let mut intro = if count == 1 {
        format!("This repository has {it} would run on this computer as you:")
    } else {
        format!("This repository has {count} {it} would run on this computer as you:")
    };
    let declined = if review.requires_post_create {
        intro.push_str("\nThis host requires post-create, so a session cannot start without it.");
        "do not start".to_owned()
    } else {
        format!("start without {them}")
    };
    let question = format!("Run {them}?  y = yes   n = no, {declined}");
    let reply = ask(intro, review.scripts.clone(), question, "cancel").await?;
    match reply {
        Reply::Yes => {
            answer(client, review, true).await?;
            Ok(true)
        }
        Reply::No if review.requires_post_create => Err(CliError::StartDeclined(
            naming_the_branch("No session was started.", review),
        )),
        Reply::No => {
            answer(client, review, false).await?;
            Ok(false)
        }
        Reply::Silent => {
            // A required script has no start without it: the repeated
            // request ends as one without a terminal does.
            if review.requires_post_create {
                eprintln!("No answer.");
            } else {
                eprintln!("No answer; starting without the scripts.");
            }
            Ok(false)
        }
        Reply::Cancelled => Err(CliError::Protocol(ProtocolError::new(
            ErrorClass::Configuration,
            "hooks_question_cancelled",
            naming_the_branch(cancelled, review),
            None,
        ))),
    }
}

/// `message`, followed by the new branch the refused start leaves behind.
fn naming_the_branch(message: &str, review: &HookReview) -> String {
    let mut message = message.to_owned();
    if let Some(branch) = &review.kept_branch {
        // Writing to a `String` cannot fail.
        let _ = write!(
            message,
            " The branch {} was kept.",
            escaped(branch.as_bytes())
        );
    }
    message
}

/// Records `allow` for every script of `review` that has a digest.
pub(crate) async fn answer(
    client: &mut Client,
    review: &HookReview,
    allow: bool,
) -> Result<(), CliError> {
    let hooks = review
        .scripts
        .iter()
        .filter_map(|script| {
            Some(RepoHookScript {
                event: script.event,
                sha256: script.sha256.clone()?,
            })
        })
        .collect();
    client
        .call::<method::ProjectAnswerHooks>(ProjectAnswerHooksParams {
            reference: review.project_id.clone(),
            hooks,
            allow,
        })
        .await?;
    Ok(())
}

/// Shows `scripts` under `intro` and reads the reply to `question` on the
/// terminal. `v` shows what was cut and asks again.
pub(crate) async fn ask(
    intro: String,
    scripts: Vec<HookReviewScript>,
    question: String,
    interrupt: &'static str,
) -> Result<Reply, CliError> {
    tokio::task::spawn_blocking(move || {
        let cut = render(&scripts, false).1;
        let mut full = false;
        loop {
            let (body, _) = render(&scripts, full);
            let offer = if cut && !full {
                "   v = show everything"
            } else {
                ""
            };
            let screen = format!("{intro}\n\n{body}\n{question}{offer}   Ctrl-C = {interrupt}\n");
            match read_reply(&screen)? {
                Key::Reply(reply) => return Ok(reply),
                Key::ShowAll if cut => full = true,
                Key::ShowAll => {}
            }
        }
    })
    .await
    .map_err(|join_error| CliError::Io(io::Error::other(join_error)))?
}

#[derive(Debug, Clone, Copy)]
enum Key {
    Reply(Reply),
    ShowAll,
}

/// Writes `screen` and waits for a key that means something. Other keys, Enter
/// among them, do nothing: both answers last, so a pasted newline must give
/// neither.
fn read_reply(screen: &str) -> Result<Key, CliError> {
    // The job may have left the foreground since it was judged.
    if !at_terminal() {
        return Ok(Key::Reply(Reply::Silent));
    }
    let stdin = io::stdin();
    // Raw before the screen, discarding what was typed ahead: a key typed
    // once the question shows is kept.
    let raw = RawTerminal::enable_discarding_input(stdin.as_raw_fd())?;
    let mut stderr = io::stderr();
    stderr.write_all(screen.replace('\n', "\r\n").as_bytes())?;
    stderr.flush()?;
    let limit = key_limit();
    let timeout = PollTimeout::try_from(limit).unwrap_or(PollTimeout::MAX);
    let key = loop {
        let mut ready = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        match poll(&mut ready, timeout) {
            Ok(0) => break Key::Reply(Reply::Silent),
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(errno) => return Err(CliError::Io(errno.into())),
        }
        // Read from the descriptor itself: a buffered reader would swallow
        // the keys behind this one.
        let mut byte = [0_u8; 1];
        match nix::unistd::read(stdin.as_raw_fd(), &mut byte) {
            Ok(0) => break Key::Reply(Reply::Cancelled),
            Ok(_) => {}
            Err(Errno::EINTR | Errno::EAGAIN) => continue,
            Err(errno) => return Err(CliError::Io(errno.into())),
        }
        match byte[0] {
            b'y' | b'Y' => break Key::Reply(Reply::Yes),
            b'n' | b'N' => break Key::Reply(Reply::No),
            b'v' | b'V' => break Key::ShowAll,
            CTRL_C | CTRL_D => break Key::Reply(Reply::Cancelled),
            _ => {}
        }
    };
    drop(raw);
    eprintln!();
    Ok(key)
}

fn key_limit() -> Duration {
    #[cfg(any(test, feature = "test-util"))]
    if let Some(millis) = std::env::var(KEY_LIMIT_ENV)
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(millis);
    }
    KEY_LIMIT
}

/// The scripts as the owner reads them, and whether anything was cut. With
/// `full` nothing is.
pub(crate) fn render(scripts: &[HookReviewScript], full: bool) -> (String, bool) {
    let mut text = String::new();
    let mut cut = false;
    for script in scripts {
        let content = script.content_base64.as_deref().and_then(|content| {
            base64::engine::general_purpose::STANDARD
                .decode(content)
                .ok()
        });
        let path = escaped(script.path.as_os_str().as_encoded_bytes());
        // Writing to a `String` cannot fail.
        let _ = write!(text, "  {}   {path}   ", script.event.as_str());
        let Some(content) = content else {
            let _ = writeln!(text, "{}", state_label(script));
            continue;
        };
        let body = content.strip_suffix(b"\n").unwrap_or(&content);
        let lines: Vec<&[u8]> = body.split(|byte| *byte == b'\n').collect();
        let plural = if lines.len() == 1 { "line" } else { "lines" };
        let _ = writeln!(text, "{} {plural}, {}", lines.len(), state_label(script));
        let shown = if full {
            lines.len()
        } else {
            lines.len().min(SHOWN_LINES)
        };
        for line in &lines[..shown] {
            let (start, left_out) = if full { (*line, 0) } else { split_line(line) };
            let _ = write!(text, "      {}", escaped(start));
            if left_out > 0 {
                cut = true;
                let _ = write!(text, " ... ({left_out} more characters)");
            }
            text.push('\n');
        }
        if shown < lines.len() {
            cut = true;
            let _ = writeln!(
                text,
                "      ... {} more lines, press v to read them",
                lines.len() - shown
            );
        }
    }
    (text, cut)
}

/// The first [`SHOWN_LINE_CHARS`] characters of `line` and how many follow.
fn split_line(line: &[u8]) -> (&[u8], usize) {
    let text = String::from_utf8_lossy(line);
    let count = text.chars().count();
    if count <= SHOWN_LINE_CHARS {
        return (line, 0);
    }
    // A byte that is not UTF-8 counts as one character here and there.
    let end = line
        .utf8_chunks()
        .flat_map(|chunk| {
            chunk
                .valid()
                .chars()
                .map(char::len_utf8)
                .chain(chunk.invalid().iter().map(|_| 1))
        })
        .take(SHOWN_LINE_CHARS)
        .sum();
    (&line[..end], count - SHOWN_LINE_CHARS)
}

/// What the owner is told about the answer on record.
pub(crate) fn state_label(script: &HookReviewScript) -> String {
    let label = match script.state {
        RepoHookState::Allowed => "allowed",
        RepoHookState::Declined if script.required => "declined, required by this host",
        RepoHookState::Declined => "declined",
        RepoHookState::New => "new",
        RepoHookState::Changed => "changed since you allowed it",
        RepoHookState::CheckoutOnly => "git rewrites it on checkout; read it with --checkout <dir>",
        RepoHookState::Unusable => {
            return format!(
                "cannot run: it {}",
                script.reason.as_deref().unwrap_or("is unusable")
            );
        }
        _ => "unknown",
    };
    label.to_owned()
}

/// `bytes` with every character a terminal would act on written as an escape;
/// a byte outside UTF-8 is written as `\xNN`.
pub(crate) fn escaped(bytes: &[u8]) -> String {
    let mut text = String::new();
    for chunk in bytes.utf8_chunks() {
        text.push_str(&crate::commands::plugin::sanitize(chunk.valid()));
        for byte in chunk.invalid() {
            // Writing to a `String` cannot fail.
            let _ = write!(text, "\\x{byte:02x}");
        }
    }
    text
}
