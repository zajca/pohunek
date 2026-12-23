//! `pohunek session take-over`: start a session here from what its host sent
//! ahead, while that host does not answer.
//!
//! Only a person decides this: the question says how old the state is and what
//! it may miss. Every end says what to do next.

// Rust guideline compliant 2026-12-23

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::time::Duration;

use pohunek_client::SESSION_NEW_REQUEST_BUDGET_MS;
use protocol::{method, PreparedSession, SessionInfo, SessionTakeOverParams};
use serde::Serialize;

use super::super::move_hosts::own_name;
use super::super::plugin::sanitize;
use super::super::session_labels::{ago, called, called_in, moved_note, sessions_of};
use super::{confirmed, daemon_refusal, inspect, run_move, MoveArgs};
use crate::client::{map_client_error, Client};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::{prime_local_aliases, NameCheckBudget, Target, LOCAL_HOST};

/// How a `session take-over` ended, as `--json` names it.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// What can be taken over here.
    Listed,
    /// The person has not agreed; nothing was changed.
    ConfirmNeeded,
    /// The session runs here.
    TakenOver,
    /// Stored here, and another host claims it too.
    Conflict,
    /// Nothing was changed.
    Refused,
}

/// The one result of a `session take-over`.
#[derive(Debug, Serialize)]
struct Ending {
    outcome: Outcome,
    /// What can be taken over, or the one session the command is about.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<PreparedSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// Commands that go on from here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    commands: Vec<String>,
    /// What the person reads.
    message: String,
}

impl Ending {
    fn new(outcome: Outcome, message: String) -> Self {
        Self {
            outcome,
            sessions: Vec::new(),
            reason: None,
            commands: Vec::new(),
            message,
        }
    }

    fn about(mut self, prepared: &PreparedSession) -> Self {
        self.sessions = vec![prepared.clone()];
        self
    }

    fn then(mut self, command: String) -> Self {
        self.commands.push(command);
        self
    }
}

/// A name as this terminal shows it.
fn name_of(prepared: &PreparedSession) -> String {
    sanitize(prepared.name.as_deref().unwrap_or(&prepared.session_id.0))
}

/// The argument that names `prepared` on the command line.
fn argument(prepared: &PreparedSession, all: &[PreparedSession]) -> String {
    called(
        &prepared.session_id.0,
        all.iter()
            .map(|one| (one.session_id.0.as_str(), one.name.as_deref())),
    )
}

/// The lines of the sessions that can be taken over.
fn lines(prepared: &[PreparedSession]) -> String {
    let mut text = String::new();
    for one in prepared {
        let _ = write!(
            text,
            "\n  {}  on {}, as it was {}: pohunek session take-over {}",
            name_of(one),
            sanitize(&one.peer.label),
            ago(one.age_seconds),
            argument(one, prepared),
        );
    }
    text
}

/// What the command came to.
enum Done {
    /// It has something to say.
    Ended(Box<Ending>),
    /// It went on as a move, which has said everything itself.
    Moved(ExitCode),
}

fn ended(ending: Ending) -> Done {
    Done::Ended(Box::new(ending))
}

pub(super) async fn run(
    host: &str,
    paths: &Paths,
    wanted: Option<&str>,
    yes: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    let ending = match drive(host, paths, wanted, yes, json).await? {
        Done::Ended(ending) => ending,
        Done::Moved(code) => return Ok(code),
    };
    let succeeded = matches!(ending.outcome, Outcome::Listed | Outcome::TakenOver);
    if json {
        print!("{}", crate::commands::render_json(&ending)?);
    } else if succeeded {
        println!("{}", ending.message);
    } else {
        eprintln!("{}", ending.message);
    }
    Ok(if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn drive(
    host: &str,
    paths: &Paths,
    wanted: Option<&str>,
    yes: bool,
    json: bool,
) -> Result<Done, CliError> {
    // Taking over imports the state and starts the agent: it is given as long
    // as creating a session is.
    let limit = Duration::from_millis(SESSION_NEW_REQUEST_BUDGET_MS.into());
    let mut client = Client::connect_with_request_timeout(host, paths, limit)
        .await?
        .into_sdk();
    let prepared = client
        .call::<method::SessionPrepared>(())
        .await
        .map_err(map_client_error)?
        .sessions;
    let own = own_name(None).await;
    let one = match choose(&prepared, wanted, json, own.as_deref()) {
        Ok(one) => one,
        Err(ending) => return Ok(Done::Ended(ending)),
    };
    let name = name_of(one);
    let peer = sanitize(&one.peer.label);
    let id = one.session_id.clone();
    let interactive = !json && std::io::stdin().is_terminal();

    let plan = client
        .call::<method::SessionTakeOver>(SessionTakeOverParams {
            session_id: id.clone(),
            confirm: false,
        })
        .await
        .map_err(map_client_error);
    let plan = match plan {
        Ok(plan) => plan,
        Err(error) if reason_of(&error).as_deref() == Some("source_answers") => {
            return source_answers(&mut client, paths, one, interactive && !yes).await;
        }
        Err(error) => return refusal(error, one, &prepared, paths).await.map(ended),
    };
    let mut one = one.clone();
    one.captured_at = plan.captured_at;
    one.age_seconds = plan.age_seconds;

    let question = format!(
        "Start {name} here as it was {} on {peer}? Anything done there later is not included, \
         but it is kept there.",
        ago(one.age_seconds)
    );
    let again = format!(
        "pohunek session take-over {} --yes",
        argument(&one, &prepared)
    );
    if !yes {
        if !interactive {
            return Ok(ended(
                Ending::new(
                    Outcome::ConfirmNeeded,
                    format!("{question}\n  to agree: {again}"),
                )
                .about(&one)
                .then(again),
            ));
        }
        if !confirmed(&format!("{question} [y/N] "))? {
            return Ok(ended(
                Ending::new(
                    Outcome::Refused,
                    format!("Nothing changed: {name} stays with {peer}."),
                )
                .about(&one),
            ));
        }
    }

    let taken = client
        .call::<method::SessionTakeOver>(SessionTakeOverParams {
            session_id: id.clone(),
            confirm: true,
        })
        .await
        .map_err(map_client_error);
    match taken {
        Ok(_) => {
            let sessions = sessions_of(LOCAL_HOST, paths).await;
            let open = format!("pohunek attach {}", called_in(&id.0, &sessions));
            Ok(ended(
                Ending::new(
                    Outcome::TakenOver,
                    format!(
                        "{name} runs here now.\n  open it: {open}\n  When {peer} answers again, \
                         the copy there is stopped and kept."
                    ),
                )
                .about(&one)
                .then(open),
            ))
        }
        Err(error) => {
            if daemon_refusal(&error).is_some_and(|e| e.code == "session_take_over_conflict") {
                let session = inspect(&mut client, &id).await?;
                return conflict(&one, &session, paths).await.map(ended);
            }
            refusal(error, &one, &prepared, paths).await.map(ended)
        }
    }
}

/// The owner answers after all, so the session can move with everything it
/// holds. A person at a terminal is offered that move at once.
async fn source_answers(
    client: &mut pohunek_client::Client,
    paths: &Paths,
    one: &PreparedSession,
    offer: bool,
) -> Result<Done, CliError> {
    let name = name_of(one);
    let peer = sanitize(&one.peer.label);
    // The owner knows this host by its overlay name, or by its identity.
    let own = match own_name(Some(&one.peer.overlay)).await {
        Some(own) => own,
        None => client
            .call::<method::HostGovernanceInspect>(())
            .await
            .map_err(map_client_error)?
            .host_id()
            .to_string(),
    };
    let theirs = sessions_of(&peer, paths).await;
    let there = called_in(&one.session_id.0, &theirs);
    let command = format!("pohunek --host {peer} session move {own} {there}");
    if offer {
        let question =
            format!("{peer} is on again. Move {name} here with everything it holds? [Y/n] ");
        if agreed_unless_no(&question)? {
            // The move is followed by asking this machine by that name.
            prime_local_aliases([own.as_str()], NameCheckBudget::Default).await?;
            let args = MoveArgs {
                to: own,
                session: Some(Target {
                    host: Some(peer.clone()),
                    session_id: there,
                }),
                all: false,
                unattended: false,
                dry_run: false,
                end_background: false,
                no_wait: false,
                wait_limit: None,
                json: false,
                cancel: false,
            };
            return Box::pin(run_move(&peer, paths, args))
                .await
                .map(Done::Moved);
        }
        return Ok(ended(
            Ending::new(
                Outcome::Refused,
                format!("Nothing changed: {name} stays on {peer}.\n  to move it: {command}"),
            )
            .about(one)
            .then(command),
        ));
    }
    let mut ending = Ending::new(
        Outcome::Refused,
        format!(
            "Not started here: {peer} is on, so {name} can be moved with everything it holds.\n  \
             run: {command}"
        ),
    )
    .about(one)
    .then(command);
    ending.reason = Some("source_answers".to_owned());
    Ok(ended(ending))
}

/// A question whose plain Enter agrees. The end of the input does not.
fn agreed_unless_no(question: &str) -> Result<bool, CliError> {
    print!("{question}");
    std::io::stdout().flush().map_err(CliError::Io)?;
    let mut answer = String::new();
    let read = std::io::stdin()
        .read_line(&mut answer)
        .map_err(CliError::Io)?;
    Ok(read > 0 && matches!(answer.trim(), "" | "y" | "Y" | "yes"))
}

/// The session the command is about, or how it ends without one.
fn choose<'a>(
    prepared: &'a [PreparedSession],
    wanted: Option<&str>,
    json: bool,
    own: Option<&str>,
) -> Result<&'a PreparedSession, Box<Ending>> {
    let listed = |message: String| {
        let mut ending = Ending::new(Outcome::Listed, message);
        ending.sessions = prepared.to_vec();
        Box::new(ending)
    };
    if let Some(wanted) = wanted {
        let found: Vec<&PreparedSession> = prepared
            .iter()
            .filter(|one| one.session_id.0 == wanted || one.name.as_deref() == Some(wanted))
            .collect();
        return match found.as_slice() {
            [one] => Ok(one),
            [] => Err(Box::new(Ending {
                sessions: prepared.to_vec(),
                ..Ending::new(
                    Outcome::Refused,
                    format!(
                        "Nothing here to start {} from: no host sent it ahead.{}",
                        sanitize(wanted),
                        offer(prepared, own)
                    ),
                )
            })),
            _ => Err(Box::new(Ending {
                sessions: prepared.to_vec(),
                ..Ending::new(
                    Outcome::Refused,
                    format!(
                        "Several sessions are named {}; say which:{}",
                        sanitize(wanted),
                        lines(prepared)
                    ),
                )
            })),
        };
    }
    match prepared {
        [one] if !json => Ok(one),
        [] => Err(listed(format!(
            "No session can be started here.{}",
            offer(prepared, own)
        ))),
        _ => Err(listed(format!(
            "Sessions that can be started here:{}",
            lines(prepared)
        ))),
    }
}

/// What can be done when the named session cannot.
fn offer(prepared: &[PreparedSession], own: Option<&str>) -> String {
    if !prepared.is_empty() {
        return format!("\n  these can be:{}", lines(prepared));
    }
    let how = own.map_or_else(
        || {
            "allow this host there as a move target that is sent ahead to (pohunek move allow-to \
             --help)"
                .to_owned()
        },
        |own| format!("run in its repository: pohunek move allow-to {own} --prepare"),
    );
    format!(
        "\n  A host sends a session ahead only when it is told to. On the host that runs it, {how}"
    )
}

/// How a take-over ends that another host contests.
async fn conflict(
    one: &PreparedSession,
    session: &SessionInfo,
    paths: &Paths,
) -> Result<Ending, CliError> {
    let id = &one.session_id.0;
    let here = called_in(id, &sessions_of(LOCAL_HOST, paths).await);
    let claimant = session
        .custody
        .as_ref()
        .and_then(|custody| custody.peer.as_ref());
    let there = match claimant {
        Some(peer) => called_in(id, &sessions_of(&sanitize(&peer.label), paths).await),
        None => id.clone(),
    };
    let Some(note) = moved_note(session, &here, &there, "pohunek") else {
        return Ok(Ending::new(
            Outcome::Conflict,
            format!("Not known which host {} belongs to.", name_of(one)),
        )
        .about(one));
    };
    let mut ending = Ending::new(Outcome::Conflict, note.text()).about(one);
    ending.commands = note
        .choices
        .iter()
        .map(|choice| choice.command.clone())
        .collect();
    Ok(ending)
}

/// The reason of a refused take-over.
fn reason_of(error: &CliError) -> Option<String> {
    let refused = daemon_refusal(error)?;
    if refused.code != "session_take_over_refused" {
        return None;
    }
    refused
        .msg
        .split_once("reason=")
        .and_then(|(_, rest)| rest.split(')').next())
        .map(str::to_owned)
}

/// The person's words for a take-over the daemon refused or did not answer.
async fn refusal(
    error: CliError,
    one: &PreparedSession,
    prepared: &[PreparedSession],
    paths: &Paths,
) -> Result<Ending, CliError> {
    let unanswered = matches!(
        error,
        CliError::Client(pohunek_client::ClientError::RequestTimeout { .. })
    );
    let reason = if unanswered {
        "outcome_unknown".to_owned()
    } else if let Some(reason) = reason_of(&error) {
        reason
    } else {
        return Err(error);
    };
    let registered = called_in(&one.session_id.0, &sessions_of(LOCAL_HOST, paths).await);
    Ok(refused_ending(
        reason,
        one,
        &registered,
        &argument(one, prepared),
    ))
}

/// `registered` names the session as this host lists it, `held` as what was
/// sent ahead.
fn refused_ending(reason: String, one: &PreparedSession, registered: &str, held: &str) -> Ending {
    let name = name_of(one);
    let peer = sanitize(&one.peer.label);
    let inspect = format!("pohunek session inspect {registered}");
    let again = format!("pohunek session take-over {held}");
    let (message, command) = match reason.as_str() {
        "owned_here" => (
            format!("{name} is already here.\n  see: {inspect}"),
            inspect,
        ),
        "move_running" => (
            format!("A move of {name} to this host is running.\n  see: {inspect}"),
            inspect,
        ),
        "preparation_changed" => (
            format!("{peer} sent a newer state while you were asked.\n  run again: {again}"),
            again,
        ),
        "outcome_unknown" => (
            format!(
                "Not known yet whether {name} was started here; it may still be starting.\n  \
                 check: {inspect}"
            ),
            inspect,
        ),
        _ => (
            format!("Not started here; nothing was changed.\n  run again: {again}"),
            again,
        ),
    };
    let mut ending = Ending::new(Outcome::Refused, message)
        .about(one)
        .then(command);
    ending.reason = Some(reason);
    ending
}
