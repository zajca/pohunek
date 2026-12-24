//! `pohunek session move` and `pohunek session take-back`.
//!
//! The daemon that owns the session carries a move out. This module asks what
//! stands in its way, puts every question first, waits for what passes by
//! itself, starts the move and follows the session until it runs on the other
//! host or is back here. Every refusal and every end says what to do next, and
//! a question is asked only of a person at a terminal.
//!
//! Nothing is recorded before the move is started: a command that ends while it
//! waits leaves the session as it is.

// Rust guideline compliant 2026-06-26

mod all;
mod take_over;

use std::collections::BTreeSet;
use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Duration;

use pohunek_client::Subscription;
use protocol::{
    event, method, AgentActivity, CustodyState, Event, MoveAwaits, MoveFinding, MoveSituation,
    MoveStep, ProtocolError, Request, SessionCustody, SessionEvent, SessionId, SessionInfo,
    SessionListParams, SessionMoveCancelParams, SessionMoveParams, SessionMoveResult, SessionState,
    SessionTakeBackParams, MOVE_COMMIT_UNANSWERED, MOVE_CONVERSATION_EXPIRED,
};
use serde::Serialize;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::time::Instant;

use super::attach::reconnect::AttachEnded;
use super::attach::run_attach;
use super::command_line::{Line, Place};
use super::move_hosts;
use super::plugin::sanitize;
use super::session::{parse_turn_timeout, resolve_target_pinned};
use super::session_labels::{called_in, moved_note, sessions_of, Effect, Screen, Step, View};
use crate::client::{map_client_error, Client, PinnedHost};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::{effective_host, is_local_host, target_host, Target, LOCAL_HOST};

/// Exit status of a move the person interrupted while watching it.
const INTERRUPTED: u8 = 130;
const BACKGROUND_WORK: &str = "background_work";
const NOT_IDLE: &str = "session_not_idle";
/// The target does not accept this host; only the person there changes that.
const SOURCE_NOT_ALLOWED: &str = "source_not_allowed";
/// This host does not let the session go to the target yet.
const CONSENT_HERE: [&str; 2] = ["target_not_allowed", "project_not_allowed"];
/// Nobody there can answer the agent's question about its folder, unless a
/// person runs the move from a terminal.
const FOLDER_TRUST: [&str; 2] = ["folder_trust_missing", "folder_trust_unknown"];
/// The reasons with which the target says it cannot tell who is calling.
const CALLER_UNKNOWN: [&str; 3] = [
    "overlay_unavailable",
    "address_not_one_peer",
    "peer_without_identity",
];
/// Set by the daemon in every session it starts.
const SESSION_ID_ENV: &str = "POHUNEK_SESSION_ID";
/// How long a move waits for the agent when nobody sits at a terminal.
const UNATTENDED_WAIT: Duration = Duration::from_mins(30);
/// How often the target is asked whether it accepts this host now.
const CONSENT_POLL: Duration = Duration::from_secs(2);
/// How many moves in a row an attached terminal follows.
const MAX_REDIRECTS: usize = 4;

/// The `session` subcommands of a move.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum MoveCommand {
    /// Move a session to another host
    ///
    /// Inside a session or its worktree the session need not be named. A
    /// working agent is waited for. Run by a session for itself, it asks and
    /// returns: the move follows its turn. The other host accepts this one
    /// once with `pohunek move allow-from`, and the command to run there is
    /// printed.
    Move {
        /// Host the session moves to, as `pohunek host list` names it.
        #[arg(value_name = "HOST")]
        to: String,
        /// The session, when it is not the one of this directory.
        session: Option<Target>,
        /// Move every running session of this host.
        #[arg(long, conflicts_with_all = ["session", "cancel"])]
        all: bool,
        /// Show what the move would meet and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// End the work the agent left running instead of refusing. That work
        /// is not started again.
        #[arg(long)]
        end_background: bool,
        /// Refuse a working agent instead of waiting for the end of its turn.
        #[arg(long)]
        no_wait: bool,
        /// Longest wait for the agent, such as `90s` or `2h`. Without it a
        /// terminal waits as long as it takes and anything else 30 minutes.
        #[arg(long, value_name = "DURATION", value_parser = parse_wait_limit, conflicts_with = "no_wait")]
        wait_limit: Option<u32>,
        /// Ask nothing, and print one machine-readable result; progress goes to
        /// standard error.
        #[arg(long)]
        json: bool,
        /// Withdraw a move that has not started yet.
        #[arg(long, conflicts_with_all = ["dry_run", "end_background", "no_wait", "wait_limit"])]
        cancel: bool,
    },

    /// Start a session here from what its host sent ahead, when that host
    /// does not answer.
    TakeOver {
        /// The session's name or id; not needed when only one can be started.
        session: Option<String>,
        /// Accept without a question that newer work on the other host is not
        /// included.
        #[arg(long)]
        yes: bool,
        /// Ask nothing and print one machine-readable result.
        #[arg(long)]
        json: bool,
    },

    /// Stop showing that another host has newer work of a session. Nothing is
    /// deleted on either host.
    Keep {
        /// Session target: `session-id` or `<host>/<session-id>`.
        target: Target,
    },

    /// Own a moved session again when its other host is gone.
    TakeBack {
        /// Session target: `session-id` or `<host>/<session-id>`.
        target: Target,
        /// Accept without a question that the other copy may still run.
        #[arg(long)]
        yes: bool,
    },
}

fn parse_wait_limit(value: &str) -> Result<u32, String> {
    parse_turn_timeout(value).map_err(|message| message.replace("--timeout", "--wait-limit"))
}

impl MoveCommand {
    /// Whether the command asked for `--json`.
    pub(crate) fn wants_json(&self) -> bool {
        matches!(
            self,
            Self::Move { json: true, .. } | Self::TakeOver { json: true, .. }
        )
    }

    /// The hosts the command selects: the named session's, or the global
    /// `--host`.
    pub(crate) fn hosts<'a>(&'a self, global: &'a str) -> Vec<&'a str> {
        match self {
            Self::Move {
                to,
                session: Some(target),
                ..
            } => vec![target_host(target, global), to],
            Self::Move {
                to, session: None, ..
            } => vec![global, to],
            Self::TakeBack { target, .. } | Self::Keep { target } => {
                vec![target_host(target, global)]
            }
            Self::TakeOver { .. } => vec![global],
        }
    }

    /// Carries out the command.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when a daemon cannot be asked.
    pub(crate) async fn run(self, global: &str, paths: &Paths) -> Result<ExitCode, CliError> {
        match self {
            Self::Move {
                to,
                session,
                all,
                dry_run,
                end_background,
                no_wait,
                wait_limit,
                json,
                cancel,
            } => {
                let host = effective_host(global, session.as_ref());
                let args = MoveArgs {
                    to,
                    session,
                    all,
                    unattended: all,
                    dry_run,
                    end_background,
                    no_wait,
                    wait_limit: wait_limit.map(|limit| Duration::from_millis(limit.into())),
                    json,
                    cancel,
                };
                run_move(&host, paths, args).await
            }
            Self::TakeOver { session, yes, json } => {
                take_over::run(global, paths, session.as_deref(), yes, json).await
            }
            Self::Keep { target } => {
                let host = effective_host(global, Some(&target));
                run_keep(&host, paths, &target).await
            }
            Self::TakeBack { target, yes } => {
                let host = effective_host(global, Some(&target));
                run_take_back(&host, paths, &target, yes).await
            }
        }
    }
}

/// What `session move` was asked.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a flag of the command line"
)]
struct MoveArgs {
    /// Host the session moves to.
    to: String,
    /// The session; inferred when absent.
    session: Option<Target>,
    /// Every running session of the host.
    all: bool,
    /// Whether the move must not count on a person to answer the agent, even
    /// from a terminal.
    unattended: bool,
    dry_run: bool,
    end_background: bool,
    no_wait: bool,
    wait_limit: Option<Duration>,
    json: bool,
    cancel: bool,
}

/// How a `session move` ended, as `--json` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// The target owns the session and it runs there, or waits to be resumed.
    Moved,
    /// A dry run that found nothing in the way.
    Planned,
    /// Nothing was changed.
    Refused,
    /// The move failed and the session stayed here.
    Stayed,
    /// Only the target knows who owns the session.
    Unknown,
    /// The person stopped the waiting or the watching.
    Interrupted,
    /// The target owns the session and could not start it.
    StartFailed,
    /// The daemon that carries the move stopped reporting.
    Lost,
    /// A session asked for its own move, which the daemon carries out later.
    Requested,
    /// A move that had not started was withdrawn.
    Cancelled,
    /// The move is approved and the agent did not finish in the time given.
    StillWaiting,
}

/// The one result of a `session move`.
#[derive(Debug, Serialize)]
struct Ending {
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<SessionId>,
    to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blockers: Vec<MoveFinding>,
    /// What the person reads.
    message: String,
    /// The commands the message names, for `--json`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    commands: Vec<Step>,
}

/// How a watched move stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// The target owns the session.
    Moved,
    /// The session stayed here, for this reason.
    StayedHere(String),
    /// Only the target knows who owns the session.
    Unknown,
    /// The move is over in some other way, which this sentence names.
    Over(&'static str),
}

/// How watching a started move ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Watched {
    /// The move did; `None` when the daemon stopped reporting.
    Ended(Option<End>),
    /// The person stopped watching; the move goes on.
    Left,
}

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    Ready,
    Interrupted,
    TimedOut,
    Lost,
}

/// The events of the daemon and the person's Ctrl-C, both taken after the last
/// question and before anything waits.
struct Watch {
    events: Subscription,
    interrupt: Signal,
}

impl Watch {
    async fn start(run: &Run<'_>) -> Result<Self, CliError> {
        // From here on Ctrl-C leaves the waiting or the watching with a
        // sentence that says what became of the session.
        let interrupt = signal(SignalKind::interrupt()).map_err(CliError::Io)?;
        Ok(Self {
            events: subscribe(run).await?,
            interrupt,
        })
    }
}

/// Where the command runs and what it repeats in the commands it suggests.
#[derive(Clone, Copy)]
struct Run<'a> {
    host: &'a str,
    paths: &'a Paths,
    args: &'a MoveArgs,
    /// Every session of the host, once it was listed.
    names: &'a OnceLock<Vec<SessionInfo>>,
}

impl Run<'_> {
    /// Whether a person can be asked.
    fn interactive(&self) -> bool {
        !self.args.json && std::io::stdin().is_terminal()
    }

    /// One line of progress.
    fn say(&self, line: &str) {
        if self.args.json {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }

    /// How a command for this host names the session `id`: by its name when no
    /// other session there has it.
    fn named(&self, id: &SessionId) -> String {
        called_in(&id.0, self.names.get().map_or(&[], Vec::as_slice))
    }

    /// The host that owns the session.
    fn place(&self) -> Place {
        Place::new(self.host, None)
    }

    /// The command that was given, to run again, with `extra` behind it.
    fn again_with(&self, extra: &[&str]) -> Line {
        let mut words = vec!["session", "move", self.args.to.as_str()];
        if let Some(session) = &self.args.session {
            words.push(&session.session_id);
        }
        words.extend_from_slice(extra);
        self.place().run(&words)
    }

    /// The command that was given, to run again.
    fn again(&self) -> Line {
        self.again_with(&[])
    }

    /// How long a move waits for the agent; `None` waits as long as it takes.
    fn wait_limit(&self) -> Option<Duration> {
        self.args
            .wait_limit
            .or_else(|| (!self.interactive()).then_some(UNATTENDED_WAIT))
    }

    fn ending(
        &self,
        outcome: Outcome,
        id: Option<&SessionId>,
        screen: impl Into<Screen>,
    ) -> Ending {
        let screen = screen.into();
        Ending {
            outcome,
            session_id: id.cloned(),
            to: self.args.to.clone(),
            reason: None,
            blockers: Vec::new(),
            message: screen.text(),
            commands: screen.steps(),
        }
    }

    async fn connect(&self) -> Result<pohunek_client::Client, CliError> {
        Ok(Client::connect(self.host, self.paths).await?.into_sdk())
    }
}

/// Moves a session to another host and watches it arrive.
async fn run_move(host: &str, paths: &Paths, args: MoveArgs) -> Result<ExitCode, CliError> {
    let names = OnceLock::new();
    let run = Run {
        host,
        paths,
        args: &args,
        names: &names,
    };
    if args.all {
        return Box::pin(all::run(&run)).await;
    }
    let ending = Box::pin(drive(&run)).await?;
    let succeeded = succeeded(ending.outcome);
    if args.json {
        eprintln!("{}", ending.message);
        print!("{}", crate::commands::render_json(&ending)?);
    } else if succeeded {
        println!("{}", ending.message);
    } else {
        eprintln!("{}", ending.message);
    }
    Ok(match ending.outcome {
        _ if succeeded => ExitCode::SUCCESS,
        Outcome::Interrupted => ExitCode::from(INTERRUPTED),
        _ => ExitCode::FAILURE,
    })
}

/// Whether an ending is what the command was run for.
fn succeeded(outcome: Outcome) -> bool {
    matches!(
        outcome,
        Outcome::Moved | Outcome::Planned | Outcome::Requested | Outcome::Cancelled
    )
}

async fn drive(run: &Run<'_>) -> Result<Ending, CliError> {
    let mut client = run.connect().await?;
    let id = match session_of(run, &mut client).await? {
        Ok(id) => id,
        Err(refusal) => return Ok(run.ending(Outcome::Refused, None, refusal)),
    };
    // A list that fails leaves the commands with the id.
    if let Ok(listed) = all::every_session(&mut client).await {
        let _first = run.names.set(listed);
    }
    let session = inspect(&mut client, &id).await?;
    let name = display_name(&session);
    let to = &run.args.to;

    if run.args.cancel {
        return cancel(run, &mut client, &id, &name).await;
    }
    if let Some(screen) = runs_there(run, &session, &name).await {
        return Ok(run.ending(Outcome::Refused, Some(&id), screen));
    }
    if moving_to(&session, to) {
        run.say(&format!(
            "A move of {name} to {to} is running; following it."
        ));
        let retry = ask(&mut client, run, &id, true, false)
            .await?
            .ok()
            .and_then(|plan| plan.retry_max_ms);
        let mut watch = Watch::start(run).await?;
        // The move may have come to its end before the watch began.
        let settled = end_of(&inspect(&mut client, &id).await?);
        let live = !session.state.is_terminal();
        let end = match settled {
            Some(end) => Some(end),
            None => match follow(run, &mut client, &mut watch, &id).await? {
                Watched::Ended(end) => end,
                Watched::Left => return Ok(left(run, &id)),
            },
        };
        return finished(run, &mut client, &mut watch, &id, live, end, retry).await;
    }

    let first = match ask(&mut client, run, &id, true, run.args.end_background).await? {
        Ok(plan) => plan,
        Err(refusal) => return Ok(run.ending(Outcome::Refused, Some(&id), refusal)),
    };
    if run.args.dry_run {
        return Ok(dry_run(run, &session, &first, &id).await);
    }
    if first.own_session {
        return request(run, &mut client, &id, &name, &first).await;
    }
    if first.awaits.is_some() {
        return approve(run, &mut client, &id, &name, &session, &first).await;
    }
    let accepted = match questions(run, &mut client, &id, &session, first).await? {
        Ok(accepted) => accepted,
        Err(ending) => return Ok(ending),
    };
    carry_out(run, &mut client, &id, &session, accepted).await
}

/// A session asks for its own move. Nothing is asked of it and nothing is
/// waited for: its turn is what the move waits on.
async fn request(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    id: &SessionId,
    name: &str,
    plan: &SessionMoveResult,
) -> Result<Ending, CliError> {
    let to = &run.args.to;
    if plan.awaits.is_none() && !plan.blockers.is_empty() {
        return Ok(refusal_ending(run, id, name, plan).await);
    }
    let started = match ask(client, run, id, false, run.args.end_background).await? {
        Ok(started) => started,
        Err(refusal) => return Ok(run.ending(Outcome::Refused, Some(id), refusal)),
    };
    let named = run.named(id);
    let screen = if started.awaits == Some(MoveAwaits::Approval) {
        Screen::says(format!(
            "Asked: {name} moves to {to} once the owner approves."
        ))
        .step(
            "the owner runs",
            Effect::ApproveMove,
            run.place().run(&["session", "move", to, &named]),
        )
        .say("  Nothing is stopped; go on working.")
    } else {
        Screen::says(format!(
            "{name} moves to {to} when this turn ends.\n  Nothing more to do: finish the answer."
        ))
        .step(
            "to stay",
            Effect::CancelRequest,
            run.place()
                .run(&["session", "move", to, &named, "--cancel"]),
        )
    };
    Ok(run.ending(Outcome::Requested, Some(id), screen))
}

/// The owner runs the move a session asked for: that approves it, and the
/// command then follows it.
async fn approve(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    id: &SessionId,
    name: &str,
    session: &SessionInfo,
    plan: &SessionMoveResult,
) -> Result<Ending, CliError> {
    let to = &run.args.to;
    let withdraw = run
        .place()
        .run(&["session", "move", to, &run.named(id), "--cancel"]);
    let busy = !session.state.is_terminal() && session.activity != Some(AgentActivity::Idle);
    if run.args.no_wait && busy {
        let screen = if plan.awaits == Some(MoveAwaits::Approval) {
            Screen::says(format!(
                "Not moved, nothing changed: the agent of {name} is working."
            ))
            .step("run again when it has finished", Effect::Move, run.again())
        } else {
            // Approved earlier, so the daemon moves it whatever is said here.
            Screen::says(format!(
                "Not moved yet: the agent of {name} is working. The move is approved and goes \
                 when its turn ends."
            ))
            .step("to stay", Effect::CancelRequest, withdraw)
        };
        let outcome = if plan.awaits == Some(MoveAwaits::Approval) {
            Outcome::Refused
        } else {
            Outcome::StillWaiting
        };
        return Ok(run.ending(outcome, Some(id), screen));
    }
    for warning in &plan.warnings {
        run.say(&format!("  note: {}", text_of(run, warning)));
    }
    let mut watch = Watch::start(run).await?;
    let deadline = run.wait_limit().map(|limit| Instant::now() + limit);
    if plan.awaits == Some(MoveAwaits::Approval) {
        if let Err(refusal) = ask(client, run, id, false, run.args.end_background).await? {
            return Ok(run.ending(Outcome::Refused, Some(id), refusal));
        }
        run.say(&format!(
            "Approved: {name} moves to {to} when its turn ends (Ctrl-C leaves it to the daemon)."
        ));
    } else {
        run.say(&format!(
            "{name} asked to move to {to}; it goes when its turn ends (Ctrl-C leaves it to the \
             daemon)."
        ));
    }
    // Until the daemon fences the session the request only stands.
    loop {
        let custody = inspect(client, id).await?.custody;
        match custody.as_ref().and_then(|custody| custody.move_step) {
            Some(MoveStep::Requested | MoveStep::Waiting) => {}
            Some(_) => break,
            None => {
                return Ok(run.ending(
                    Outcome::Stayed,
                    Some(id),
                    Screen::says(format!("Not moved: the request ended. {name} stays here.")).step(
                        "see why",
                        Effect::Inspect,
                        run.place().run(&["notifications", "list"]),
                    ),
                ))
            }
        }
        let next = tokio::select! {
            _interrupted = watch.interrupt.recv() => return Ok(left(run, id)),
            () = until(deadline) => {
                let screen = Screen::says(format!(
                    "Approved, not moved yet: the agent of {name} did not finish in time. It \
                     moves to {to} when its turn ends."
                ))
                .step("to stay", Effect::CancelRequest, withdraw);
                return Ok(run.ending(Outcome::StillWaiting, Some(id), screen));
            }
            next = watch.events.next_event() => next?,
        };
        if next.is_none() {
            break;
        }
    }
    let live = !session.state.is_terminal();
    let end = match standing(client, id).await? {
        Some(end) => Some(end),
        None => match follow(run, client, &mut watch, id).await? {
            Watched::Ended(end) => end,
            Watched::Left => return Ok(left(run, id)),
        },
    };
    finished(run, client, &mut watch, id, live, end, plan.retry_max_ms).await
}

/// Withdraws a move that has not started.
async fn cancel(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    id: &SessionId,
    name: &str,
) -> Result<Ending, CliError> {
    let withdrawn = client
        .call::<method::SessionMoveCancel>(SessionMoveCancelParams {
            session_id: id.clone(),
        })
        .await;
    match withdrawn.map_err(map_client_error) {
        Ok(_) => Ok(run.ending(
            Outcome::Cancelled,
            Some(id),
            format!("Withdrawn: {name} stays here."),
        )),
        Err(error) => match daemon_refusal(&error).map(|refused| refused.code.as_str()) {
            Some("move_not_cancellable") => Ok(run.ending(
                Outcome::Refused,
                Some(id),
                Screen::says(format!(
                    "Nothing to withdraw: no move of {name} is waiting to start."
                ))
                .step(
                    "see",
                    Effect::Inspect,
                    run.place().run(&["session", "inspect", &run.named(id)]),
                ),
            )),
            _ => Err(error),
        },
    }
}

/// Everything a person is asked, before anything is waited for. Returns the
/// background work they agreed to end.
async fn questions(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    id: &SessionId,
    session: &SessionInfo,
    mut plan: SessionMoveResult,
) -> Result<Result<BTreeSet<String>, Ending>, CliError> {
    let name = display_name(session);
    let to = &run.args.to;
    let all = run.args.end_background;
    if has_hard_blocker(&plan) {
        return Ok(Err(refusal_ending(run, id, &name, &plan).await));
    }
    if plan.blockers.iter().any(needs_consent_here) {
        let Some(repository) = plan.repository.clone() else {
            return Ok(Err(refusal_ending(run, id, &name, &plan).await));
        };
        // Only a person at this host's terminal may widen where its sessions
        // go.
        if !run.interactive() || !is_local_host(run.host) {
            return Ok(Err(refusal_ending(run, id, &name, &plan).await));
        }
        let question = format!(
            "Allow sessions of {} to move to {to}? [y/N] ",
            sanitize(&repository)
        );
        if !confirmed(&question)? {
            return Ok(Err(run.ending(
                Outcome::Refused,
                Some(id),
                format!("Nothing changed: {name} stays here."),
            )));
        }
        match move_hosts::allow_to(to, run.paths, vec![repository], None, None).await? {
            Ok(allowed) => {
                for line in allowed.replaced(to) {
                    run.say(&line);
                }
            }
            Err(refusal) => return Ok(Err(run.ending(Outcome::Refused, Some(id), refusal))),
        }
        plan = match ask(client, run, id, true, all).await? {
            Ok(plan) => plan,
            Err(refusal) => return Ok(Err(run.ending(Outcome::Refused, Some(id), refusal))),
        };
        if has_hard_blocker(&plan) || plan.blockers.iter().any(needs_consent_here) {
            return Ok(Err(refusal_ending(run, id, &name, &plan).await));
        }
    }
    let left = background(&plan);
    let mut accepted = BTreeSet::new();
    if !left.is_empty() {
        if !run.interactive() {
            return Ok(Err(refusal_ending(run, id, &name, &plan).await));
        }
        let mut question = String::from("Work left running would be lost:\n");
        for blocker in &left {
            question.push_str("  - ");
            question.push_str(&text_of(run, blocker));
            question.push('\n');
        }
        question.push_str("End it and move? [y/N] ");
        if !confirmed(&question)? {
            return Ok(Err(run.ending(
                Outcome::Refused,
                Some(id),
                format!("Nothing changed: {name} stays here."),
            )));
        }
        accepted = left.iter().map(|blocker| blocker.detail.clone()).collect();
    }
    run.say(&format!(
        "Moving {name} ({}) to {to}.",
        sanitize(&session.agent)
    ));
    for warning in &plan.warnings {
        run.say(&format!("  note: {}", text_of(run, warning)));
    }
    Ok(Ok(accepted))
}

/// Waits for what passes by itself, then starts the move and follows it.
async fn carry_out(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    id: &SessionId,
    session: &SessionInfo,
    accepted: BTreeSet<String>,
) -> Result<Ending, CliError> {
    let name = display_name(session);
    let mut watch = Watch::start(run).await?;
    let deadline = run.wait_limit().map(|limit| Instant::now() + limit);
    let stopped = |run: &Run<'_>| {
        run.ending(
            Outcome::Interrupted,
            Some(id),
            format!("Stopped waiting; nothing was stopped. {name} stays here."),
        )
    };
    let (mut waited_for_turn, mut waited_for_consent) = (false, false);
    loop {
        // A fresh plan after every wait: what was true before may not be now.
        // Asking the target takes a while, so a Ctrl-C ends the waiting here.
        let planned = tokio::select! {
            _interrupted = watch.interrupt.recv() => return Ok(stopped(run)),
            planned = ask(client, run, id, true, run.args.end_background) => planned?,
        };
        let plan = match planned {
            Ok(plan) => plan,
            Err(refusal) => return Ok(run.ending(Outcome::Refused, Some(id), refusal)),
        };
        let new_work = background(&plan)
            .iter()
            .any(|blocker| !accepted.contains(&blocker.detail));
        if has_hard_blocker(&plan) || plan.blockers.iter().any(needs_consent_here) || new_work {
            return Ok(refusal_ending(run, id, &name, &plan).await);
        }
        if plan.blockers.iter().any(|b| b.code == SOURCE_NOT_ALLOWED) {
            if !run.interactive() || waited_for_consent {
                return Ok(refusal_ending(run, id, &name, &plan).await);
            }
            waited_for_consent = true;
            match wait_for_consent(run, client, &mut watch, deadline).await? {
                Waited::Interrupted => return Ok(stopped(run)),
                Waited::Ready | Waited::TimedOut | Waited::Lost => continue,
            }
        }
        if plan.blockers.iter().any(|b| b.code == NOT_IDLE) {
            if run.args.no_wait {
                return Ok(refusal_ending(run, id, &name, &plan).await);
            }
            let refuse = |screen: Screen| {
                let mut ending = run.ending(Outcome::Refused, Some(id), screen);
                ending.blockers.clone_from(&plan.blockers);
                ending
            };
            match wait_for_turn(run, client, &mut watch, id, deadline, waited_for_turn).await? {
                Waited::Ready => {
                    waited_for_turn = true;
                    continue;
                }
                Waited::Interrupted => return Ok(stopped(run)),
                Waited::TimedOut => {
                    return Ok(refuse(
                        Screen::says(format!(
                            "Not moved, nothing was stopped: the agent of {name} did not finish \
                             in time."
                        ))
                        .step(
                            "run again when it has, or wait longer",
                            Effect::MoveWaitingLonger,
                            run.again_with(&["--wait-limit", "2h"]),
                        ),
                    ))
                }
                Waited::Lost => {
                    return Ok(refuse(
                        Screen::says(
                            "Not moved, nothing was stopped: this daemon stopped reporting.",
                        )
                        .step("run again", Effect::Move, run.again()),
                    ))
                }
            }
        }
        // A Ctrl-C that came while the plan was made stops the move from
        // starting.
        if interrupted(&mut watch).await {
            return Ok(stopped(run));
        }
        let live = !session.state.is_terminal();
        let end_background = run.args.end_background || !accepted.is_empty();
        match ask(client, run, id, false, end_background).await? {
            Ok(_started) => {}
            Err(refusal) => return Ok(run.ending(Outcome::Refused, Some(id), refusal)),
        }
        let end = match follow(run, client, &mut watch, id).await? {
            Watched::Ended(end) => end,
            Watched::Left => return Ok(left(run, id)),
        };
        // A prompt that arrived before the stop sends the move back to waiting.
        if end == Some(End::StayedHere(NOT_IDLE.to_owned())) && !run.args.no_wait {
            waited_for_turn = false;
            continue;
        }
        return finished(run, client, &mut watch, id, live, end, plan.retry_max_ms).await;
    }
}

/// What a move would meet, changing nothing.
async fn dry_run(
    run: &Run<'_>,
    session: &SessionInfo,
    plan: &SessionMoveResult,
    id: &SessionId,
) -> Ending {
    let name = display_name(session);
    if !plan.blockers.is_empty() {
        return refusal_ending(run, id, &name, plan).await;
    }
    let mut screen = Screen::says(format!(
        "Would move {name} ({}) to {}.",
        sanitize(&session.agent),
        run.args.to
    ));
    for warning in &plan.warnings {
        screen = screen.say(format!("  note: {}", text_of(run, warning)));
    }
    run.ending(Outcome::Planned, Some(id), screen)
}

fn needs_consent_here(blocker: &MoveFinding) -> bool {
    CONSENT_HERE.contains(&blocker.code.as_str())
}

/// Whether something stands in the way that neither a question nor waiting
/// removes.
fn has_hard_blocker(plan: &SessionMoveResult) -> bool {
    plan.blockers.iter().any(|blocker| {
        !needs_consent_here(blocker)
            && ![BACKGROUND_WORK, NOT_IDLE, SOURCE_NOT_ALLOWED].contains(&blocker.code.as_str())
    })
}

fn background(plan: &SessionMoveResult) -> Vec<&MoveFinding> {
    plan.blockers
        .iter()
        .filter(|blocker| blocker.code == BACKGROUND_WORK)
        .collect()
}

/// Waits until the agent is done with its turn. `seen_idle` says a wait already
/// ended and the plan still found the agent busy, so only a change counts.
async fn wait_for_turn(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    watch: &mut Watch,
    id: &SessionId,
    deadline: Option<Instant>,
    mut seen_idle: bool,
) -> Result<Waited, CliError> {
    let mut said = None;
    loop {
        let session = inspect(client, id).await?;
        let idle = session.state.is_terminal()
            || (session.state == SessionState::Running
                && session.activity == Some(AgentActivity::Idle));
        if idle && !seen_idle {
            return Ok(Waited::Ready);
        }
        seen_idle = false;
        let blocked = session.activity == Some(AgentActivity::Blocked);
        if !idle && said != Some(blocked) {
            said = Some(blocked);
            let limit = run
                .wait_limit()
                .map_or_else(String::new, |limit| format!(", at most {}", spoken(limit)));
            run.say(&if blocked {
                format!(
                    "  waiting: the agent waits for your answer; give it with `{}` (Ctrl-C to \
                     stop waiting{limit})",
                    run.place().attach(&run.named(id))
                )
            } else {
                format!("  waiting for the end of the turn (Ctrl-C to stop waiting{limit})")
            });
        }
        loop {
            let next = tokio::select! {
                _interrupted = watch.interrupt.recv() => return Ok(Waited::Interrupted),
                () = until(deadline) => return Ok(Waited::TimedOut),
                next = watch.events.next_event() => next?,
            };
            let Some(received) = next else {
                return Ok(Waited::Lost);
            };
            if may_have_missed(&received) || concerns(&received, id) {
                break;
            }
        }
    }
}

/// Waits until the person on the target accepts this host.
async fn wait_for_consent(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    watch: &mut Watch,
    deadline: Option<Instant>,
) -> Result<Waited, CliError> {
    let to = &run.args.to;
    let own_id = client
        .call::<method::HostGovernanceInspect>(())
        .await
        .map_err(map_client_error)?
        .host_id()
        .to_string();
    let asked = Screen::says(format!("{to} does not accept sessions from this host yet."));
    run.say(&format!(
        "{}\n  waiting for that (Ctrl-C to stop waiting)",
        allow_from_here(asked, run).await.text()
    ));
    loop {
        // A target that cannot be asked right now is asked again.
        if let Ok(target) = Client::connect(to, run.paths).await {
            let listed = target.into_sdk().call::<method::MovePeers>(()).await;
            if listed.is_ok_and(|list| list.receive.iter().any(|peer| peer.host_id == own_id)) {
                return Ok(Waited::Ready);
            }
        }
        tokio::select! {
            _interrupted = watch.interrupt.recv() => return Ok(Waited::Interrupted),
            () = until(deadline) => return Ok(Waited::TimedOut),
            () = tokio::time::sleep(CONSENT_POLL) => {}
        }
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// A duration in the largest unit that keeps it whole.
fn spoken(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3600 && seconds.is_multiple_of(3600) {
        format!("{} h", seconds / 3600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else if seconds > 0 {
        format!("{seconds} s")
    } else {
        format!("{} ms", duration.as_millis())
    }
}

/// Takes back a session whose other host is gone.
async fn run_keep(host: &str, paths: &Paths, target: &Target) -> Result<ExitCode, CliError> {
    let pinned = PinnedHost::resolve(host).await?;
    let id = SessionId(
        resolve_target_pinned(&pinned, paths, target)
            .await?
            .session_id,
    );
    let mut client = Client::connect_pinned(&pinned, paths).await?.into_sdk();
    let kept = client
        .call::<method::SessionKeep>(id)
        .await
        .map_err(map_client_error)?;
    println!(
        "{} stays as it is here. Nothing was deleted; the other copy stays on its host.",
        display_name(&kept.session)
    );
    Ok(ExitCode::SUCCESS)
}

async fn run_take_back(
    host: &str,
    paths: &Paths,
    target: &Target,
    yes: bool,
) -> Result<ExitCode, CliError> {
    let pinned = PinnedHost::resolve(host).await?;
    let id = SessionId(
        resolve_target_pinned(&pinned, paths, target)
            .await?
            .session_id,
    );
    let place = Place::new(host, None);
    let named = called_in(&id.0, &sessions_of(host, paths).await);
    // Only the host itself decides this, so the command is one to run there.
    let agreeing = place.only_there(&["session", "take-back", &named, "--yes"]);
    let agreeing = if agreeing.run_on.is_some() {
        agreeing.to_string()
    } else {
        format!("run: {agreeing}")
    };
    if !yes {
        let question = "Take this session back? A copy on the other host may keep running until \
                        that host is reached again, and what was done there is not included.";
        if !std::io::stdin().is_terminal() {
            eprintln!("Not taken back, nothing changed. {question}\n  To accept that, {agreeing}");
            return Ok(ExitCode::FAILURE);
        }
        if !confirmed(&format!("{question}\nTake it back? [y/N] "))? {
            println!("Nothing changed.");
            return Ok(ExitCode::FAILURE);
        }
    }
    let mut client = Client::connect_pinned(&pinned, paths).await?.into_sdk();
    let taken = client
        .call::<method::SessionTakeBack>(SessionTakeBackParams {
            session_id: id,
            confirm: true,
        })
        .await
        .map_err(map_client_error);
    let taken = match taken {
        Ok(taken) => taken,
        Err(error)
            if daemon_refusal(&error)
                .is_some_and(|refused| refused.code == "session_take_back_local_only") =>
        {
            eprintln!(
                "Not taken back, nothing changed: only {host} itself does this.\n  {agreeing}"
            );
            return Ok(ExitCode::FAILURE);
        }
        Err(error) => return Err(error),
    };
    let every = sessions_of(host, paths).await;
    let named = called_in(&taken.session.id.0, &every);
    println!("{}", taken_back(&taken.session, &named, &place));
    Ok(ExitCode::SUCCESS)
}

/// What the person can do with the session they own again.
fn taken_back(session: &SessionInfo, named: &str, place: &Place) -> String {
    let name = display_name(session);
    let expired = session
        .custody
        .as_ref()
        .is_some_and(|custody| custody.reason.as_deref() == Some(MOVE_CONVERSATION_EXPIRED));
    if expired {
        let cwd = session.cwd.display().to_string();
        format!(
            "{name} is here again, but its conversation here expired.\n  start a \
             new session in its worktree: {}",
            place.run(&[
                "session",
                "new",
                "--agent",
                &sanitize(&session.agent),
                "--cwd",
                &sanitize(&cwd),
            ])
        )
    } else {
        format!(
            "{name} is here again. Resume it with: {}",
            place.run(&["session", "resume", named])
        )
    }
}

/// The session the command names, or the one it was run for: the session it
/// runs inside, else the one whose worktree holds the current directory.
async fn session_of(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
) -> Result<Result<SessionId, Screen>, CliError> {
    if let Some(given) = &run.args.session {
        let pinned = PinnedHost::resolve(run.host).await?;
        let resolved = resolve_target_pinned(&pinned, run.paths, given).await?;
        return Ok(Ok(SessionId(resolved.session_id)));
    }
    let unnamed = |words: String| {
        Screen::says(words).step(
            "see them",
            Effect::Inspect,
            run.place().run(&["session", "list"]),
        )
    };
    if !is_local_host(run.host) {
        return Ok(Err(unnamed(format!(
            "Not moved: which session of {} is meant cannot be told from here.",
            run.host
        ))));
    }
    if let Some(own) = std::env::var_os(SESSION_ID_ENV)
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
    {
        return Ok(Ok(SessionId(own)));
    }
    let here = std::env::current_dir().ok();
    let listed = client
        .call::<method::SessionList>(SessionListParams {
            filters: Vec::new(),
            ..SessionListParams::default()
        })
        .await
        .map_err(map_client_error)?;
    let mut matching: Vec<&SessionInfo> = here.as_deref().map_or_else(Vec::new, |here| {
        listed
            .iter()
            .filter(|session| {
                session
                    .worktree_path
                    .as_deref()
                    .is_some_and(|worktree| here.starts_with(worktree))
            })
            .filter(|session| {
                session
                    .custody
                    .as_ref()
                    .is_none_or(|custody| custody.state != CustodyState::Away)
            })
            .collect()
    });
    match (matching.pop(), matching.as_slice()) {
        (Some(only), []) => Ok(Ok(only.id.clone())),
        (None, _) => Ok(Err(unnamed(
            "Not moved: no session works in this directory.".to_owned(),
        ))),
        (Some(last), more) => {
            let _first = run.names.set(listed.clone());
            let mut screen = Screen::says("Not moved: several sessions work in this directory.");
            for session in more.iter().copied().chain([last]) {
                screen = screen.step(
                    format!("move {}", display_name(session)),
                    Effect::Move,
                    run.place()
                        .run(&["session", "move", &run.args.to, &run.named(&session.id)]),
                );
            }
            Ok(Err(screen))
        }
    }
}

/// How the move of `id` stands by its record; `None` while it runs.
async fn standing(
    client: &mut pohunek_client::Client,
    id: &SessionId,
) -> Result<Option<End>, CliError> {
    let error = match inspect(client, id).await {
        Ok(session) => return Ok(end_of(&session)),
        Err(error) => error,
    };
    match daemon_refusal(&error).map(|refused| refused.code.as_str()) {
        Some("session_not_found") => Ok(Some(End::Over("the session was removed here"))),
        Some("session_moved") => Ok(Some(End::Moved)),
        _ => Err(error),
    }
}

async fn inspect(
    client: &mut pohunek_client::Client,
    id: &SessionId,
) -> Result<SessionInfo, CliError> {
    client
        .call::<method::SessionInspect>(id.clone())
        .await
        .map_err(map_client_error)
}

async fn subscribe(run: &Run<'_>) -> Result<Subscription, CliError> {
    subscribe_to(run.host, run.paths).await
}

async fn subscribe_to(host: &str, paths: &Paths) -> Result<Subscription, CliError> {
    let request = Request::new(
        super::request_id(method::SUBSCRIBE),
        method::SUBSCRIBE,
        serde_json::Value::Null,
    )
    .map_err(pohunek_client::ClientError::from)?;
    let client = Client::connect(host, paths).await?.into_sdk();
    Ok(client.subscribe(&request).await?)
}

/// A refusal of `session.move`: the daemon's code and what the person reads.
struct Refusal {
    code: String,
    text: Screen,
}

/// Sends `session.move`. A refusal the person can act on is its text.
async fn ask(
    client: &mut pohunek_client::Client,
    run: &Run<'_>,
    id: &SessionId,
    plan_only: bool,
    end_background: bool,
) -> Result<Result<SessionMoveResult, Screen>, CliError> {
    let answered = plan_or_start(client, run, id, plan_only, end_background).await?;
    Ok(answered.map_err(|refused| refused.text))
}

/// [`ask`] that keeps the code of the refusal.
async fn plan_or_start(
    client: &mut pohunek_client::Client,
    run: &Run<'_>,
    id: &SessionId,
    plan_only: bool,
    end_background: bool,
) -> Result<Result<SessionMoveResult, Refusal>, CliError> {
    let answered = client
        .call::<method::SessionMove>(SessionMoveParams {
            session_id: id.clone(),
            to: run.args.to.clone(),
            plan_only,
            end_background,
            unattended: run.args.unattended || !run.interactive(),
        })
        .await;
    let error = match answered {
        Ok(result) => return Ok(Ok(result)),
        Err(error) => map_client_error(error),
    };
    let Some(refused) = daemon_refusal(&error) else {
        return Err(error);
    };
    let code = refused.code.clone();
    match refusal(run, id, refused).await {
        Some(text) => Ok(Err(Refusal { code, text })),
        None => Err(error),
    }
}

/// What a daemon answered, whichever machine it runs on.
fn daemon_refusal(error: &CliError) -> Option<&ProtocolError> {
    match error {
        CliError::Protocol(refused)
        | CliError::Client(pohunek_client::ClientError::RemoteProtocol {
            source: refused, ..
        }) => Some(refused),
        _ => None,
    }
}

/// Adds what to do on the target so that it accepts sessions of the source.
async fn allow_from_here(screen: Screen, run: &Run<'_>) -> Screen {
    let to = &run.args.to;
    match move_hosts::name_towards(run.host, to).await {
        Some(source) => screen.step(
            "accept this host",
            Effect::AllowSource,
            Place::new(to, None).only_there(&["move", "allow-from", &source]),
        ),
        None => screen.say(format!(
            "  on {to}, accept sessions of the host that runs this one: pohunek move allow-from, \
             with its name in `pohunek host list` there"
        )),
    }
}

/// The reason a daemon put into its message, as `reason=<word>`.
fn reason_in(message: &str) -> Option<&str> {
    let (_, rest) = message.split_once("reason=")?;
    rest.split([' ', ')']).next()
}

/// A refusal of `session.move` the person can act on, and its machine reason.
async fn refusal(run: &Run<'_>, id: &SessionId, error: &ProtocolError) -> Option<Screen> {
    let to = &run.args.to;
    let again = run.again();
    let screen = match error.code.as_str() {
        "move_peer_not_allowed" => match reason_in(&error.msg) {
            Some("ambiguous") => Screen::says(format!(
                "Not moved, nothing changed: several move targets are named {to}."
            ))
            .step(
                "pair the one that is meant again",
                Effect::AllowTarget,
                run.place().only_there(&["move", "allow-to", to]),
            ),
            Some(reason) if reason != "not_listed" && !CALLER_UNKNOWN.contains(&reason) => {
                Screen::says(format!(
                    "Not moved, nothing changed: {to} refused this host ({reason})."
                ))
                .step("then", Effect::Move, again)
            }
            Some(reason) if CALLER_UNKNOWN.contains(&reason) => Screen::says(format!(
                "Not moved, nothing changed: {to} cannot tell which host is calling ({reason})."
            ))
            .step(
                "see why",
                Effect::Inspect,
                Place::new(to, None).only_there(&["doctor"]),
            )
            .step("then", Effect::Move, again),
            _ => {
                let screen = Screen::says(format!(
                    "Not moved, nothing changed: {to} is not a move target yet."
                ))
                .step(
                    "allow it",
                    Effect::AllowTarget,
                    run.place().only_there(&["move", "allow-to", to]),
                );
                allow_from_here(screen, run)
                    .await
                    .step("then", Effect::Move, again)
            }
        },
        "move_peer_unreachable" => {
            Screen::says(format!("Not moved, nothing changed: {to} does not answer.")).step(
                "check that it is on and runs pohunek, then",
                Effect::Move,
                again,
            )
        }
        "session_move_unsupported" => Screen::says(
            "Not moved, nothing changed: this daemon does not move sessions; update pohunek.",
        ),
        "move_request_open" => {
            // The request that waits may be for another host than this one.
            let pending = match run.connect().await {
                Ok(mut client) => inspect(&mut client, id)
                    .await
                    .ok()
                    .and_then(|session| session.custody)
                    .and_then(|custody| custody.peer)
                    .map(|peer| sanitize(&peer.label)),
                Err(_) => None,
            };
            let pending = pending.as_deref().unwrap_or(to);
            Screen::says(format!(
                "Not moved: a move of the session to {pending} waits already."
            ))
            .step(
                "withdraw it first",
                Effect::CancelRequest,
                run.place()
                    .run(&["session", "move", pending, &run.named(id), "--cancel"]),
            )
        }
        "move_blocked" => Screen::says(
            "Not moved: the session changed while the move was being started.",
        )
        .step("run", Effect::Move, again),
        _ => return None,
    };
    Some(screen)
}

fn confirmed(question: &str) -> Result<bool, CliError> {
    print!("{question}");
    std::io::stdout().flush().map_err(CliError::Io)?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(CliError::Io)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// The text of a finding as this terminal reads it.
fn text_of(run: &Run<'_>, finding: &MoveFinding) -> String {
    let to = &run.args.to;
    let detail = sanitize(&finding.detail).replace("<host>", to);
    if finding.on_target {
        format!("on {to}: {detail}")
    } else if let Some(host) = run.place().host() {
        // Commands and lists it names are those of the host that owns the
        // session.
        format!("on {host}: {detail}")
    } else {
        detail
    }
}

/// What stands in the way, and the commands that clear what a command can.
async fn refused(run: &Run<'_>, name: &str, plan: &SessionMoveResult) -> Screen {
    let mut screen = Screen::says(format!("Not moved, nothing changed: {name} stays here."));
    for blocker in &plan.blockers {
        screen = screen.say(format!("  - {}", text_of(run, blocker)));
    }
    let has = |codes: &[&str]| {
        plan.blockers
            .iter()
            .any(|blocker| codes.contains(&blocker.code.as_str()))
    };
    let to = &run.args.to;
    let unlisted = has(&CONSENT_HERE);
    if unlisted || has(&["peer_identity_differs"]) {
        let mut words = vec!["move", "allow-to", to.as_str()];
        if let Some(repository) = plan.repository.as_deref() {
            words.extend(["--project", repository]);
        }
        screen = screen.step(
            "allow it",
            Effect::AllowTarget,
            run.place().only_there(&words),
        );
    }
    let unwelcome = has(&[SOURCE_NOT_ALLOWED]);
    // A target that was never paired does not accept this host either.
    if unwelcome || has(&["target_not_allowed"]) {
        screen = allow_from_here(screen, run).await;
    }
    if unlisted || unwelcome || has(&["peer_identity_differs"]) {
        screen = screen.step("then", Effect::Move, run.again());
    }
    if has(&FOLDER_TRUST) {
        // A session that asked for itself has no terminal to answer from.
        let how = if plan.own_session {
            "the owner runs it in a terminal outside this session"
        } else {
            "in a terminal, run"
        };
        screen = screen.step(how, Effect::Move, run.again());
    }
    if has(&[BACKGROUND_WORK]) {
        screen = screen.step(
            "to end that work with the move",
            Effect::MoveEndingBackground,
            run.again_with(&["--end-background"]),
        );
    }
    screen
}

/// The ending of a move that the blockers of `plan` refuse.
async fn refusal_ending(
    run: &Run<'_>,
    id: &SessionId,
    name: &str,
    plan: &SessionMoveResult,
) -> Ending {
    let mut ending = run.ending(Outcome::Refused, Some(id), refused(run, name, plan).await);
    ending.blockers.clone_from(&plan.blockers);
    ending
}

fn display_name(session: &SessionInfo) -> String {
    session
        .name
        .as_deref()
        .map_or_else(|| session.id.0.clone(), sanitize)
}

/// Whether a move of the session to `to` is under way.
fn moving_to(session: &SessionInfo, to: &str) -> bool {
    session.custody.as_ref().is_some_and(|custody| {
        matches!(
            custody.state,
            CustodyState::Fenced | CustodyState::Releasing
        ) && names_peer(custody, to)
    })
}

/// The answer to a move to the host that already owns the session; `None` when
/// another host, or this one, owns it.
async fn runs_there(run: &Run<'_>, session: &SessionInfo, name: &str) -> Option<Screen> {
    let to = &run.args.to;
    let custody = session
        .custody
        .as_ref()
        .filter(|custody| names_peer(custody, to))?;
    match custody.situation? {
        MoveSituation::MovedAway => Some(Screen::default().line(
            format!("{name} already runs on {to}"),
            Effect::Open,
            Place::new(to, None).attach(name),
        )),
        // The choices say what becomes of the work that is here.
        MoveSituation::NewerWorkHere => {
            let view = View::of(run.host).await;
            moved_note(session, name, name, &view).map(|note| note.screen())
        }
        _ => None,
    }
}

fn names_peer(custody: &SessionCustody, to: &str) -> bool {
    custody
        .peer
        .as_ref()
        .is_some_and(|peer| peer.label.eq_ignore_ascii_case(to) || peer.host_id == to)
}

/// How the move stands by `session`; `None` while it runs.
///
/// Read only after the move was seen to run, so every state that is not the
/// running move is its end.
fn end_of(session: &SessionInfo) -> Option<End> {
    let Some(custody) = session.custody.as_ref() else {
        return Some(End::StayedHere(String::new()));
    };
    match custody.state {
        CustodyState::Releasing if custody.reason.as_deref() == Some(MOVE_COMMIT_UNANSWERED) => {
            Some(End::Unknown)
        }
        CustodyState::Fenced | CustodyState::Releasing => None,
        CustodyState::Away => Some(End::Moved),
        CustodyState::Owner => match custody.move_step {
            Some(MoveStep::Requested | MoveStep::Waiting) => None,
            Some(MoveStep::RolledBack) => {
                Some(End::StayedHere(custody.reason.clone().unwrap_or_default()))
            }
            Some(MoveStep::TakenBack) => Some(End::Over("the session was taken back here")),
            _ => Some(End::StayedHere(String::new())),
        },
        CustodyState::Superseded => Some(End::Over("another host took the session over")),
        CustodyState::Conflict => Some(End::Over("two hosts claim the session now")),
        CustodyState::Unknown => Some(End::Over("a newer pohunek handles the session")),
    }
}

/// Whether events before `received` may have been lost, or enough time has
/// passed to look.
fn may_have_missed(received: &Event) -> bool {
    matches!(
        received.event(),
        event::SUBSCRIPTION_LAGGED | event::HEARTBEAT
    )
}

/// Whether `received` can change what the agent of `id` does.
fn concerns(received: &Event, id: &SessionId) -> bool {
    updated(received, id).is_some()
        || (matches!(
            received.event(),
            event::AGENT_STATE | event::BACKGROUND_STATE
        ) && received.payload()["session_id"] == id.0.as_str())
}

/// The session `id` as `received` reports it.
fn updated(received: &Event, id: &SessionId) -> Option<SessionEvent> {
    (received.event() == event::SESSION_UPDATED)
        .then(|| serde_json::from_value::<SessionEvent>(received.payload().clone()).ok())
        .flatten()
        .filter(|updated| updated.session.id == *id)
}

/// Whether the person has pressed Ctrl-C since the watch began.
async fn interrupted(watch: &mut Watch) -> bool {
    tokio::select! {
        biased;
        _interrupted = watch.interrupt.recv() => true,
        () = std::future::ready(()) => false,
    }
}

/// The words for the step a move is at.
fn step_line(session: &SessionInfo) -> Option<&'static str> {
    match session.custody.as_ref()?.move_step? {
        MoveStep::Fenced | MoveStep::Stopping => Some("stopping the agent"),
        MoveStep::Captured => Some("sending"),
        MoveStep::Releasing => Some("handing over"),
        _ => None,
    }
}

/// What the person reads when they stop watching a move that goes on.
fn left(run: &Run<'_>, id: &SessionId) -> Ending {
    run.ending(
        Outcome::Interrupted,
        Some(id),
        Screen::says("\nThe move goes on without this terminal.").step(
            "see how it ends",
            Effect::Inspect,
            run.place().run(&["session", "inspect", &run.named(id)]),
        ),
    )
}

/// Watches the started move until it ends; `None` when the daemon stops
/// reporting. A Ctrl-C ends the command here.
async fn follow(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    watch: &mut Watch,
    id: &SessionId,
) -> Result<Watched, CliError> {
    let mut shown = None;
    let mut show = |session: &SessionInfo| {
        let step = step_line(session);
        if let Some(line) = step.filter(|_| step != shown) {
            shown = step;
            run.say(&format!("  {line}"));
        }
    };
    loop {
        let next = tokio::select! {
            _interrupted = watch.interrupt.recv() => return Ok(Watched::Left),
            next = watch.events.next_event() => next?,
        };
        let Some(received) = next else {
            // The daemon ended the stream; its record says where the move is.
            return Ok(Watched::Ended(standing(client, id).await?));
        };
        // An event may have been dropped; the record still says where the
        // move is.
        if may_have_missed(&received) {
            if let Some(end) = standing(client, id).await? {
                return Ok(Watched::Ended(Some(end)));
            }
            continue;
        }
        let Some(updated) = updated(&received, id) else {
            continue;
        };
        show(&updated.session);
        if end_of(&updated.session).is_some() {
            // An event can be older than the move; the record is not.
            if let Some(end) = standing(client, id).await? {
                return Ok(Watched::Ended(Some(end)));
            }
        }
    }
}

/// What a move that ended means for the person.
async fn finished(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    watch: &mut Watch,
    id: &SessionId,
    live: bool,
    end: Option<End>,
    retry_max_ms: Option<u64>,
) -> Result<Ending, CliError> {
    let to = &run.args.to;
    Ok(match end {
        Some(End::Moved) => tokio::select! {
            _interrupted = watch.interrupt.recv() => run.ending(
                Outcome::Interrupted,
                Some(id),
                Screen::says(format!("\n{to} owns the session.")).step(
                    "see how its start ends",
                    Effect::Inspect,
                    Place::new(to, None).run(&["session", "inspect", &id.0]),
                ),
            ),
            arrived = arrived(run, id, live) => arrived,
        },
        Some(End::StayedHere(reason)) => {
            let why = match reason.as_str() {
                "move_peer_unreachable" => format!("{to} stopped answering"),
                NOT_IDLE => "the agent started working again".to_owned(),
                BACKGROUND_WORK => "the agent started work in the background".to_owned(),
                "move_staging_failed" => format!("{to} could not take the content"),
                "move_peer_not_allowed" => format!("{to} no longer accepts this host"),
                "" => "the move ended".to_owned(),
                other => format!("it failed ({})", sanitize(other)),
            };
            // Nothing is stopped when the agent turned out to be busy.
            let agent = if live && reason != NOT_IDLE {
                " Its agent is being started again."
            } else {
                ""
            };
            let mut ending = run.ending(
                Outcome::Stayed,
                Some(id),
                Screen::says(format!("Not moved: {why}. The session stays here.{agent}")).step(
                    "run again",
                    Effect::Move,
                    run.again(),
                ),
            );
            ending.reason = Some(reason).filter(|reason| !reason.is_empty());
            ending
        }
        Some(End::Over(what)) => run.ending(
            Outcome::Stayed,
            Some(id),
            Screen::says(format!("The move is over: {what}.")).step(
                "see",
                Effect::Inspect,
                run.place().run(&["session", "inspect", &run.named(id)]),
            ),
        ),
        Some(End::Unknown) => {
            let since = inspect(client, id)
                .await?
                .custody
                .and_then(|custody| custody.since);
            run.ending(
                Outcome::Unknown,
                Some(id),
                unknown(run, id, since.as_deref(), retry_max_ms),
            )
        }
        None => run.ending(
            Outcome::Lost,
            Some(id),
            Screen::says("The daemon stopped reporting; the move goes on there.").step(
                "see how it ends",
                Effect::Inspect,
                run.place().run(&["session", "inspect", &run.named(id)]),
            ),
        ),
    })
}

/// The screen of a handover nobody answered. The design puts no end to it, so
/// what is said is when the next question comes.
fn unknown(run: &Run<'_>, id: &SessionId, since: Option<&str>, retry: Option<u64>) -> Screen {
    let to = &run.args.to;
    // The daemon writes UTC timestamps.
    let since = since
        .and_then(|at| Some(format!(" since {} {} UTC", at.get(..10)?, at.get(11..16)?)))
        .unwrap_or_default();
    let within = retry.map_or_else(String::new, |retry| {
        format!(" within {}", spoken(Duration::from_millis(retry)))
    });
    let named = run.named(id);
    Screen::says(format!(
        "Not known yet whether {to} took the session: it did not answer.\n  This is not \
         finished. Work here is paused{since}; nothing is lost.\n  It settles by itself: {to} is \
         asked again{within} of being reachable. There is no time limit."
    ))
    .step(
        format!("Worry if {to} has been reachable longer than that and it is still paused"),
        Effect::Inspect,
        run.place().run(&["session", "inspect", &named]),
    )
    .step(
        format!("Only if {to} is gone for good"),
        Effect::KeepThisCopy,
        run.place().only_there(&["session", "take-back", &named]),
    )
}

/// Whether the session, now owned by the target, runs there.
async fn arrived(run: &Run<'_>, id: &SessionId, live: bool) -> Ending {
    let to = &run.args.to;
    let there = if is_local_host(to) { LOCAL_HOST } else { to };
    let theirs = called_in(&id.0, &sessions_of(there, run.paths).await);
    let place = Place::new(to, None);
    let look = place.run(&["session", "inspect", &theirs]);
    if !live {
        return run.ending(
            Outcome::Moved,
            Some(id),
            Screen::says(format!("Moved. {to} owns the session.")).step(
                "resume it there",
                Effect::Resume,
                place.run(&["session", "resume", &theirs]),
            ),
        );
    }
    let (outcome, screen) = match started_on(run, id).await {
        Ok(Some(MoveStep::Running | MoveStep::Away)) if is_local_host(to) => (
            Outcome::Moved,
            Screen::says("Moved. It runs here now.").step(
                "open it",
                Effect::Open,
                place.attach(&theirs),
            ),
        ),
        Ok(Some(MoveStep::Running | MoveStep::Away)) => (
            Outcome::Moved,
            Screen::default().line(
                format!("Moved. The agent runs on {to}"),
                Effect::Open,
                place.attach(&theirs),
            ),
        ),
        Ok(Some(MoveStep::NeedsAttention)) => (
            Outcome::Moved,
            Screen::default().line(
                format!("Moved. The agent on {to} waits for you"),
                Effect::Open,
                place.attach(&theirs),
            ),
        ),
        Ok(Some(MoveStep::StartFailed)) => (
            Outcome::StartFailed,
            Screen::says(format!(
                "Moved, but the agent did not start on {to}. The session is there."
            ))
            .step("see why", Effect::Inspect, look),
        ),
        Ok(_) | Err(_) => (
            Outcome::Lost,
            Screen::says(format!(
                "Moved: {to} owns the session, but its start cannot be seen from here."
            ))
            .step("look", Effect::Inspect, look),
        ),
    };
    run.ending(outcome, Some(id), screen)
}

/// The step the start of the session ends at on the target.
async fn started_on(run: &Run<'_>, id: &SessionId) -> Result<Option<MoveStep>, CliError> {
    start_step(&run.args.to, run.paths, id).await
}

/// The step the start of the session `id` ends at on `host`, or `Away` when
/// that host no longer owns it.
async fn start_step(
    host: &str,
    paths: &Paths,
    id: &SessionId,
) -> Result<Option<MoveStep>, CliError> {
    let mut subscription = subscribe_to(host, paths).await?;
    let mut client = Client::connect(host, paths).await?.into_sdk();
    // Waits only while the start is open: whatever else the record says has
    // happened to the session since.
    let settled = |session: &SessionInfo| {
        let live = !session.state.is_terminal();
        let Some(custody) = session.custody.as_ref() else {
            return Some(if live {
                MoveStep::Running
            } else {
                MoveStep::StartFailed
            });
        };
        if custody.state != CustodyState::Owner {
            return Some(MoveStep::Away);
        }
        match custody.move_step {
            Some(MoveStep::Staging | MoveStep::Committed | MoveStep::Starting) => None,
            Some(step @ (MoveStep::NeedsAttention | MoveStep::StartFailed)) => Some(step),
            _ if live => Some(MoveStep::Running),
            step => Some(step.unwrap_or(MoveStep::StartFailed)),
        }
    };
    if let Some(step) = settled(&inspect(&mut client, id).await?) {
        return Ok(Some(step));
    }
    while let Some(received) = subscription.next_event().await? {
        if may_have_missed(&received) {
            if let Some(step) = settled(&inspect(&mut client, id).await?) {
                return Ok(Some(step));
            }
        } else if let Some(step) = updated(&received, id).and_then(|new| settled(&new.session)) {
            return Ok(Some(step));
        }
    }
    Ok(settled(&inspect(&mut client, id).await?))
}

/// Where a session an attach was on has gone.
enum Left {
    /// Nowhere: no move explains the end of the attach.
    Nowhere,
    /// A move was running and ended with the session still here.
    Stayed,
    /// Another host owns it, under the name this host knows it by. `waited`
    /// says the running move was already announced.
    Moved {
        to: String,
        epoch: Option<u64>,
        waited: bool,
    },
    /// Only the target knows who owns it.
    Unknown { to: String },
}

/// Attaches to the session and follows it when it moves: the person ends up on
/// the host that owns it, or reads the command that takes them there.
pub(crate) async fn attach_following(
    host: &str,
    paths: &Paths,
    target: &Target,
    take: bool,
    viewer: bool,
) -> Result<(), CliError> {
    let mut id = SessionId(target.session_id.clone());
    let (mut host, mut target) = (host.to_owned(), target.clone());
    let mut epoch = 0;
    let mut named = true;
    for _hop in 0..=MAX_REDIRECTS {
        let mut attached = Box::pin(run_attach(&host, paths, &target, take, viewer)).await;
        // What the daemon knows no session by may be the name of one. An id
        // costs no lookup, and a name two sessions have is refused with both.
        let unknown = attached.as_ref().is_err_and(|error| {
            daemon_refusal(error).is_some_and(|refused| refused.code == "session_not_found")
        });
        if std::mem::take(&mut named) && unknown {
            let resolved = async {
                let pinned = PinnedHost::resolve(&host).await?;
                resolve_target_pinned(&pinned, paths, &target).await
            };
            match resolved.await {
                Ok(resolved) if resolved.session_id != target.session_id => {
                    id = SessionId(resolved.session_id.clone());
                    target = resolved;
                    attached = Box::pin(run_attach(&host, paths, &target, take, viewer)).await;
                }
                Err(ambiguous @ CliError::AmbiguousSessionName { .. }) => return Err(ambiguous),
                // The daemon's own refusal says more than a lookup that failed.
                _ => {}
            }
        }
        let refused = match &attached {
            // The person left.
            Ok(AttachEnded::Left) => return Ok(()),
            // Only a terminal is taken along; a piped attach ends as it did.
            Ok(_) if !std::io::stdout().is_terminal() => return Ok(()),
            Ok(_) => None,
            Err(error) => match daemon_refusal(error).map(|refused| refused.code.as_str()) {
                Some("session_moved" | "session_moving" | "session_not_running") => Some(()),
                _ => return attached.map(drop),
            },
        };
        // A stream a move closed ends with a session that stayed when the
        // move was rolled back before it could be asked about.
        let moving = matches!(attached, Ok(AttachEnded::Moving));
        match whereabouts(&host, paths, &id, moving).await? {
            Left::Stayed if refused.is_none() => {
                eprintln!("[pohunek] the move did not happen; attaching here again");
            }
            Left::Nowhere | Left::Stayed => return attached.map(drop),
            Left::Unknown { to } => {
                let named = called_in(&id.0, &sessions_of(&host, paths).await);
                eprintln!(
                    "[pohunek] not known yet whether {to} took the session\n  see: {}",
                    Place::new(&host, None).run(&["session", "inspect", &named])
                );
                return Ok(());
            }
            Left::Moved {
                to,
                epoch: next,
                waited,
            } => {
                // An epoch that does not grow is a loop of redirects.
                if let Some(next) = next {
                    if next <= epoch {
                        return attached.map(drop);
                    }
                    epoch = next;
                }
                if !matches!(
                    start_step(&to, paths, &id).await,
                    Ok(Some(
                        MoveStep::Running | MoveStep::NeedsAttention | MoveStep::Away
                    ))
                ) {
                    let named = called_in(&id.0, &sessions_of(&host, paths).await);
                    eprintln!(
                        "[pohunek] the session moved to {to}, which cannot be attached from here \
                         now\n  run when it can: {}",
                        Place::new(&to, None).attach(&named)
                    );
                    return Ok(());
                }
                // A person who watched the move has read where it goes.
                if !waited {
                    eprintln!("[pohunek] the session moved to {to}; attaching there");
                }
                target.host = Some(to.clone());
                host = to;
            }
        }
    }
    eprintln!(
        "[pohunek] the session moved too often to follow; see: pohunek session list --all-hosts"
    );
    Ok(())
}

/// Asks `host` where the session went, waiting out a move that is running.
async fn whereabouts(
    host: &str,
    paths: &Paths,
    id: &SessionId,
    moving: bool,
) -> Result<Left, CliError> {
    // A host that cannot be asked explains nothing.
    let Ok(mut events) = subscribe_to(host, paths).await else {
        return Ok(Left::Nowhere);
    };
    let mut client = Client::connect(host, paths).await?.into_sdk();
    let mut waited = false;
    loop {
        let session = match client.call::<method::SessionInspect>(id.clone()).await {
            Ok(session) => session,
            Err(error) => {
                // Where it went outlives the session's record on this host.
                let gone = map_client_error(error);
                return Ok(daemon_refusal(&gone)
                    .filter(|refused| refused.code == "session_moved")
                    .and_then(|refused| refused.details.as_ref()?.owner_host.as_ref())
                    .map_or(Left::Nowhere, |owner| Left::Moved {
                        to: sanitize(&owner.label),
                        // The record that held the epoch is gone.
                        epoch: None,
                        waited,
                    }));
            }
        };
        let Some(custody) = session.custody else {
            return Ok(Left::Nowhere);
        };
        let to = custody
            .peer
            .as_ref()
            .map_or_else(String::new, |peer| sanitize(&peer.label));
        match custody.state {
            CustodyState::Away => {
                return Ok(Left::Moved {
                    to,
                    epoch: Some(custody.epoch),
                    waited,
                })
            }
            CustodyState::Releasing
                if custody.reason.as_deref() == Some(MOVE_COMMIT_UNANSWERED) =>
            {
                return Ok(Left::Unknown { to })
            }
            CustodyState::Fenced | CustodyState::Releasing => {
                if !waited {
                    eprintln!(
                        "[pohunek] the session is moving to {to}; attaching there when it \
                         arrives"
                    );
                    waited = true;
                }
            }
            _ if waited || moving => return Ok(Left::Stayed),
            _ => return Ok(Left::Nowhere),
        }
        loop {
            let Some(received) = events.next_event().await? else {
                return Ok(Left::Unknown { to });
            };
            if may_have_missed(&received) || updated(&received, id).is_some() {
                break;
            }
        }
    }
}
