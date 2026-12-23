//! `pohunek session move <host> --all`: every running session of a host, one
//! result each.
//!
//! All sessions are checked first and every question is put before anything
//! stops. Sessions whose agent is idle move one after another; a working agent
//! is waited for without holding the others back. A session that cannot move
//! is named with its reasons and the rest go on. What concerns the target as a
//! whole is said once.

// Rust guideline compliant 2026-06-26

use std::collections::VecDeque;
use std::process::ExitCode;

use pohunek_client::Subscription;
use protocol::{
    method, AgentActivity, CustodyState, MoveAwaits, MoveStep, SessionId, SessionInfo,
    SessionListParams, SessionMoveResult,
};
use serde::Serialize;
use tokio::time::Instant;

use super::super::session_labels::{Effect, Screen};
use super::{
    ask, background, concerns, confirmed, daemon_refusal, display_name, dry_run, finished, follow,
    has_hard_blocker, inspect, left, may_have_missed, moving_to, needs_consent_here, plan_or_start,
    refused, succeeded, text_of, until, wait_for_consent, End, Ending, MoveArgs, Outcome, Run,
    Waited, Watch, Watched, INTERRUPTED, NOT_IDLE, SESSION_ID_ENV, SOURCE_NOT_ALLOWED,
    UNATTENDED_WAIT,
};
use crate::client::map_client_error;
use crate::commands::move_hosts;
use crate::commands::plugin::sanitize;
use crate::error::CliError;
use crate::target::{is_local_host, Target};

/// Sessions asked for per `session.list` call, so that no answer outgrows one
/// control line.
const PAGE: u32 = 100;

/// Refusals that are true of every session, because they concern the target or
/// this daemon.
const HOST_WIDE: [&str; 4] = [
    "move_peer_not_allowed",
    "move_peer_unreachable",
    "move_transport_unsupported",
    "session_move_unsupported",
];

/// One session of the run, with the command that would move it on its own.
struct One {
    args: MoveArgs,
    id: SessionId,
    session: SessionInfo,
    plan: SessionMoveResult,
    /// Whether the person was told that this session is waited for.
    told: bool,
}

impl One {
    fn run<'a>(&'a self, all: &Run<'a>) -> Run<'a> {
        Run {
            host: all.host,
            paths: all.paths,
            args: &self.args,
            names: all.names,
        }
    }
}

/// What the command reports.
#[derive(Debug, Default)]
struct Report {
    endings: Vec<Ending>,
    /// Stopped sessions, which `--all` leaves where they are.
    stopped: usize,
}

#[derive(Serialize)]
struct Document<'a> {
    to: &'a str,
    sessions: &'a [Ending],
    stopped_left: usize,
}

impl Report {
    /// Records how one session ended and says it at once.
    fn add(&mut self, run: &Run<'_>, ending: Ending) {
        if run.args.json || !succeeded(ending.outcome) {
            eprintln!("{}", ending.message);
        } else {
            println!("{}", ending.message);
        }
        self.endings.push(ending);
    }

    fn close(self, run: &Run<'_>) -> Result<ExitCode, CliError> {
        let interrupted = self
            .endings
            .iter()
            .any(|ending| ending.outcome == Outcome::Interrupted);
        let stayed = self.endings.iter().any(|ending| !succeeded(ending.outcome));
        if run.args.json {
            print!(
                "{}",
                crate::commands::render_json(&Document {
                    to: &run.args.to,
                    sessions: &self.endings,
                    stopped_left: self.stopped,
                })?
            );
        } else {
            self.summarize(run);
        }
        Ok(if interrupted {
            ExitCode::from(INTERRUPTED)
        } else if stayed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        })
    }

    fn summarize(&self, run: &Run<'_>) {
        // What was said about the command as a whole is about no session.
        let outcomes: Vec<Outcome> = self
            .endings
            .iter()
            .filter(|ending| ending.session_id.is_some())
            .map(|ending| ending.outcome)
            .collect();
        if self.endings.is_empty() {
            println!("No running session to move.");
        } else if !run.args.dry_run && !outcomes.is_empty() {
            let count = |wanted| {
                outcomes
                    .iter()
                    .filter(|outcome| **outcome == wanted)
                    .count()
            };
            let moved = count(Outcome::Moved);
            let later = count(Outcome::Requested);
            let other = outcomes.len() - moved - later;
            let later = if later == 0 {
                String::new()
            } else {
                format!(", {later} to move when their turn ends")
            };
            let other = if other == 0 {
                String::new()
            } else {
                format!(", {other} not (see above)")
            };
            println!(
                "{moved} of {} sessions moved{later}{other}.",
                outcomes.len()
            );
        }
        if self.stopped > 0 {
            println!(
                "Stopped sessions left here: {}.\n  see them: {} session list",
                self.stopped,
                run.pohunek()
            );
        }
    }
}

/// The arguments of the command that moves `id` on its own.
fn alone(run: &Run<'_>, id: &SessionId) -> MoveArgs {
    MoveArgs {
        session: Some(Target {
            host: None,
            session_id: id.0.clone(),
        }),
        all: false,
        ..run.args.clone()
    }
}

/// Moves every running session of the host.
pub(super) async fn run(run: &Run<'_>) -> Result<ExitCode, CliError> {
    let mut report = Report::default();
    if is_local_host(run.host) && std::env::var_os(SESSION_ID_ENV).is_some_and(|id| !id.is_empty())
    {
        let screen = Screen::default().line(
            "Not moved: `--all` is the owner's command. A session moves itself with",
            Effect::Move,
            format!("pohunek session move {}", run.args.to),
        );
        report.add(run, run.ending(Outcome::Refused, None, screen));
        return report.close(run);
    }
    let mut client = run.connect().await?;
    let mut candidates = Vec::new();
    let mut running = Vec::new();
    let every = every_session(&mut client).await?;
    let _first = run.names.set(every.clone());
    for session in every {
        sort(run, session, &mut report, &mut candidates, &mut running);
    }
    let Some(checked) = plan_all(run, &mut client, &mut report, candidates).await? else {
        return report.close(run);
    };
    if run.args.dry_run {
        preview(run, &mut report, &checked, &running);
        return report.close(run);
    }
    let checked = consent_here(run, &mut client, &mut report, checked).await?;
    let movable = settle(run, &mut client, &mut report, checked).await;
    if !movable.is_empty() || !running.is_empty() {
        execute(run, &mut client, &mut report, movable, running).await?;
    }
    report.close(run)
}

/// Checks every candidate; `None` when what one met holds for all of them.
async fn plan_all(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    report: &mut Report,
    candidates: Vec<SessionInfo>,
) -> Result<Option<Vec<One>>, CliError> {
    let mut checked = Vec::new();
    for session in candidates {
        let id = session.id.clone();
        let args = alone(run, &id);
        let one = Run {
            args: &args,
            ..*run
        };
        match call(client, &one, &id, true).await {
            Ok(plan) => checked.push(One {
                args,
                id,
                session,
                plan,
                told: false,
            }),
            Err(Refused::Host(text)) => {
                report.add(run, run.ending(Outcome::Refused, None, text));
                return Ok(None);
            }
            Err(Refused::Session(text)) => {
                report.add(run, one.ending(Outcome::Refused, Some(&id), text));
            }
            Err(Refused::Lost(error)) => return Err(error),
        }
    }
    Ok(Some(checked))
}

/// What the run would meet, changing nothing.
fn preview(run: &Run<'_>, report: &mut Report, checked: &[One], running: &[SessionInfo]) {
    for one in checked {
        let ending = dry_run(&one.run(run), &one.session, &one.plan, &one.id);
        report.add(run, ending);
    }
    for session in running {
        let message = format!(
            "{} is already moving to {}.",
            display_name(session),
            run.args.to
        );
        let ending = run.ending(Outcome::Planned, Some(&session.id), message);
        report.add(run, ending);
    }
}

/// Reports the sessions that do not move now and returns the others.
async fn settle(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    report: &mut Report,
    checked: Vec<One>,
) -> Vec<One> {
    let mut movable = Vec::new();
    for one in checked {
        let own = one.run(run);
        let name = display_name(&one.session);
        if has_hard_blocker(&one.plan) || one.plan.blockers.iter().any(needs_consent_here) {
            report.add(run, refusal(&own, &one.id, &name, &one.plan));
        } else if let Some(awaits) = one.plan.awaits {
            let ending = approve(client, &own, &one.id, &name, awaits).await;
            report.add(run, ending);
        } else if !background(&one.plan).is_empty() {
            report.add(run, refusal(&own, &one.id, &name, &one.plan));
        } else {
            movable.push(one);
        }
    }
    movable
}

/// Follows the moves that run, waits for the target's consent once, and moves
/// the rest.
async fn execute(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    report: &mut Report,
    movable: Vec<One>,
    running: Vec<SessionInfo>,
) -> Result<(), CliError> {
    let mut watch = Watch::start(run).await?;
    for session in running {
        let args = alone(run, &session.id);
        let one = Run {
            args: &args,
            ..*run
        };
        let ending = finish_running(client, &one, &mut watch, &session).await;
        let stop = ending.outcome == Outcome::Interrupted;
        report.add(run, ending);
        if stop {
            not_started(run, report, movable);
            return Ok(());
        }
    }
    let unwelcome = movable.iter().any(|one| {
        one.plan
            .blockers
            .iter()
            .any(|blocker| blocker.code == SOURCE_NOT_ALLOWED)
    });
    // Without a person here the plan of each session refuses it.
    if unwelcome && run.interactive() {
        match wait_for_consent(run, client, &mut watch).await {
            Ok(Waited::Interrupted) => {
                not_started(run, report, movable);
                return Ok(());
            }
            Ok(_) => {}
            Err(error) => {
                lost(run, report, movable, &error.to_string());
                return Ok(());
            }
        }
    }
    carry_out(run, client, &mut watch, report, movable.into()).await;
    Ok(())
}

/// Every session of the daemon, page by page.
pub(super) async fn every_session(
    client: &mut pohunek_client::Client,
) -> Result<Vec<SessionInfo>, CliError> {
    let mut all: Vec<SessionInfo> = Vec::new();
    loop {
        let page = client
            .call::<method::SessionList>(SessionListParams {
                limit: Some(PAGE),
                cursor: all.last().map(|last| last.id.0.clone()),
                ..SessionListParams::default()
            })
            .await
            .map_err(map_client_error)?;
        let full = page.len() >= PAGE as usize;
        all.extend(page);
        if !full {
            return Ok(all);
        }
    }
}

/// Puts `session` where the run takes it up, or says why it does not.
fn sort(
    run: &Run<'_>,
    session: SessionInfo,
    report: &mut Report,
    candidates: &mut Vec<SessionInfo>,
    running: &mut Vec<SessionInfo>,
) {
    if session.external == Some(true) {
        return;
    }
    let name = display_name(&session);
    let custody = session.custody.as_deref();
    let peer = custody
        .and_then(|custody| custody.peer.as_ref())
        .map_or_else(String::new, |peer| sanitize(&peer.label));
    let here = custody.map_or(CustodyState::Owner, |custody| custody.state);
    let skipped = match here {
        // Another host owns it; nothing of it is here to move.
        CustodyState::Away | CustodyState::Superseded => return,
        CustodyState::Fenced | CustodyState::Releasing => {
            if moving_to(&session, &run.args.to) {
                return running.push(session);
            }
            Screen::says(format!("{name} is already moving to {peer}."))
        }
        CustodyState::Owner => {
            let asked = custody.is_some_and(|custody| {
                matches!(
                    custody.move_step,
                    Some(MoveStep::Requested | MoveStep::Waiting)
                )
            });
            if asked && !peer.eq_ignore_ascii_case(&run.args.to) {
                Screen::says(format!(
                    "{name} asked to move to {peer} and keeps that request."
                ))
            } else if session.state.is_terminal() {
                report.stopped += 1;
                return;
            } else {
                return candidates.push(session);
            }
        }
        _ => Screen::says(format!(
            "{name} is not moved: its ownership needs a decision."
        ))
        .step(
            "see",
            Effect::Inspect,
            format!(
                "{} session inspect {}",
                run.pohunek(),
                run.named(&session.id)
            ),
        ),
    };
    let ending = run.ending(Outcome::Refused, Some(&session.id), skipped);
    report.add(run, ending);
}

/// Why `session.move` of one session was not carried out.
enum Refused {
    /// Holds for every session: the target or this daemon refuses all.
    Host(Screen),
    Session(Screen),
    /// This daemon cannot be asked.
    Lost(CliError),
}

/// Sends `session.move` for `id` and says whom a failure concerns.
async fn call(
    client: &mut pohunek_client::Client,
    run: &Run<'_>,
    id: &SessionId,
    plan_only: bool,
) -> Result<SessionMoveResult, Refused> {
    let answered = plan_or_start(client, run, id, plan_only, run.args.end_background).await;
    match answered {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(refusal)) if HOST_WIDE.contains(&refusal.code.as_str()) => {
            Err(Refused::Host(refusal.text))
        }
        Ok(Err(refusal)) => Err(Refused::Session(refusal.text)),
        Err(error) => match daemon_refusal(&error) {
            Some(refused) if HOST_WIDE.contains(&refused.code.as_str()) => Err(Refused::Host(
                Screen::says(format!("Not moved, nothing changed: {error}")),
            )),
            Some(_) => Err(Refused::Session(Screen::says(format!(
                "Not moved: {}: {error}",
                id.0
            )))),
            None => Err(Refused::Lost(error)),
        },
    }
}

fn refusal(run: &Run<'_>, id: &SessionId, name: &str, plan: &SessionMoveResult) -> Ending {
    let mut ending = run.ending(
        Outcome::Refused,
        Some(id),
        refused(run, name, &plan.blockers),
    );
    ending.blockers.clone_from(&plan.blockers);
    ending
}

/// Asks once for every repository this host does not yet let go to the target.
async fn consent_here(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    report: &mut Report,
    checked: Vec<One>,
) -> Result<Vec<One>, CliError> {
    let needs = |one: &One| {
        !has_hard_blocker(&one.plan) && one.plan.blockers.iter().any(needs_consent_here)
    };
    let mut repositories: Vec<String> = checked
        .iter()
        .filter(|one| needs(one))
        .filter_map(|one| one.plan.repository.clone())
        .collect();
    repositories.sort();
    repositories.dedup();
    // Only a person at this host's terminal may widen where its sessions go.
    if repositories.is_empty() || !run.interactive() || !is_local_host(run.host) {
        return Ok(checked);
    }
    let listed: Vec<String> = repositories.iter().map(|name| sanitize(name)).collect();
    let question = format!(
        "Allow sessions of {} to move to {}? [y/N] ",
        listed.join(", "),
        run.args.to
    );
    if !confirmed(&question)? {
        return Ok(checked);
    }
    if let Err(text) =
        move_hosts::allow_to(&run.args.to, run.paths, repositories, None, None).await?
    {
        report.add(run, run.ending(Outcome::Refused, None, text));
        return Ok(checked.into_iter().filter(|one| !needs(one)).collect());
    }
    let mut again = Vec::new();
    for mut one in checked {
        if needs(&one) {
            let own = one.run(run);
            match call(client, &own, &one.id, true).await {
                Ok(plan) => one.plan = plan,
                Err(Refused::Host(text) | Refused::Session(text)) => {
                    let ending = own.ending(Outcome::Refused, Some(&one.id), text);
                    report.add(run, ending);
                    continue;
                }
                Err(Refused::Lost(error)) => return Err(error),
            }
        }
        again.push(one);
    }
    Ok(again)
}

/// Approves a session's own request to go to the target; the daemon carries it
/// out after the turn, so the run does not wait for it.
async fn approve(
    client: &mut pohunek_client::Client,
    run: &Run<'_>,
    id: &SessionId,
    name: &str,
    awaits: MoveAwaits,
) -> Ending {
    let to = &run.args.to;
    if awaits == MoveAwaits::Approval {
        match call(client, run, id, false).await {
            Ok(_approved) => {}
            Err(Refused::Host(text) | Refused::Session(text)) => {
                return run.ending(Outcome::Refused, Some(id), text)
            }
            Err(Refused::Lost(error)) => {
                return run.ending(
                    Outcome::Lost,
                    Some(id),
                    Screen::says(format!("Not known whether {name} was approved: {error}")).step(
                        "look",
                        Effect::Inspect,
                        format!("{} session inspect {}", run.pohunek(), run.named(id)),
                    ),
                )
            }
        }
    }
    run.ending(
        Outcome::Requested,
        Some(id),
        format!("{name} asked to move to {to}; it goes when its turn ends."),
    )
}

/// The move was started and can no longer be watched from here.
fn goes_on(run: &Run<'_>, id: &SessionId, why: &CliError) -> Ending {
    run.ending(
        Outcome::Lost,
        Some(id),
        Screen::says(format!(
            "This daemon stopped answering ({why}); the started move goes on there."
        ))
        .step(
            "see how it ends",
            Effect::Inspect,
            format!("{} session inspect {}", run.pohunek(), run.named(id)),
        ),
    )
}

/// Watches a move that already runs.
async fn finish_running(
    client: &mut pohunek_client::Client,
    run: &Run<'_>,
    watch: &mut Watch,
    session: &SessionInfo,
) -> Ending {
    watch_running(client, run, watch, session)
        .await
        .unwrap_or_else(|error| goes_on(run, &session.id, &error))
}

async fn watch_running(
    client: &mut pohunek_client::Client,
    run: &Run<'_>,
    watch: &mut Watch,
    session: &SessionInfo,
) -> Result<Ending, CliError> {
    let id = &session.id;
    run.say(&format!(
        "A move of {} to {} is running; following it.",
        display_name(session),
        run.args.to
    ));
    let retry = ask(client, run, id, true, false)
        .await?
        .ok()
        .and_then(|plan| plan.retry_max_ms);
    // The move may have come to its end before the watch began.
    let end = match super::end_of(&inspect(client, id).await?) {
        Some(end) => Some(end),
        None => match follow(run, client, watch, id).await? {
            Watched::Ended(end) => end,
            Watched::Left => return Ok(left(run, id)),
        },
    };
    finished(
        run,
        client,
        watch,
        id,
        !session.state.is_terminal(),
        end,
        retry,
    )
    .await
}

fn not_started(run: &Run<'_>, report: &mut Report, rest: impl IntoIterator<Item = One>) {
    for one in rest {
        let message = format!(
            "{} stays here: its move was not started.",
            display_name(&one.session)
        );
        report.add(
            run,
            run.ending(Outcome::Interrupted, Some(&one.id), message),
        );
    }
}

/// What one attempt at a session came to.
enum Attempt {
    Ended(Ending),
    /// The agent works; the session is taken up again.
    Busy,
    /// Nothing was started and no session can be.
    Refused(Refused),
}

/// Moves one session if its agent is idle.
async fn attempt(
    client: &mut pohunek_client::Client,
    watch: &mut Watch,
    run: &Run<'_>,
    one: &One,
) -> Attempt {
    let id = &one.id;
    let name = display_name(&one.session);
    let stays = |text| Attempt::Ended(run.ending(Outcome::Refused, Some(id), text));
    // A fresh plan: what was true when it was checked may not be now.
    let plan = match call(client, run, id, true).await {
        Ok(plan) => plan,
        Err(Refused::Session(text)) => return stays(text),
        Err(refused) => return Attempt::Refused(refused),
    };
    if plan
        .blockers
        .iter()
        .any(|blocker| blocker.code != NOT_IDLE || run.args.no_wait)
    {
        return Attempt::Ended(refusal(run, id, &name, &plan));
    }
    if !plan.blockers.is_empty() {
        return Attempt::Busy;
    }
    run.say(&format!(
        "Moving {name} ({}) to {}.",
        sanitize(&one.session.agent),
        run.args.to
    ));
    for warning in &plan.warnings {
        run.say(&format!("  note: {}", text_of(run, warning)));
    }
    match call(client, run, id, false).await {
        Ok(_started) => {}
        Err(Refused::Session(text)) => return stays(text),
        Err(refused) => return Attempt::Refused(refused),
    }
    match see_through(client, watch, run, id, plan.retry_max_ms).await {
        Ok(Some(ending)) => Attempt::Ended(ending),
        Ok(None) => Attempt::Busy,
        Err(error) => Attempt::Ended(goes_on(run, id, &error)),
    }
}

/// Watches the started move of `id`; `None` when it went back to waiting.
async fn see_through(
    client: &mut pohunek_client::Client,
    watch: &mut Watch,
    run: &Run<'_>,
    id: &SessionId,
    retry_max_ms: Option<u64>,
) -> Result<Option<Ending>, CliError> {
    let end = match follow(run, client, watch, id).await? {
        Watched::Ended(end) => end,
        Watched::Left => return Ok(Some(left(run, id))),
    };
    // A prompt that arrived before the stop sends the move back to waiting.
    if end == Some(End::StayedHere(NOT_IDLE.to_owned())) && !run.args.no_wait {
        return Ok(None);
    }
    finished(run, client, watch, id, true, end, retry_max_ms)
        .await
        .map(Some)
}

/// Whether the person has pressed Ctrl-C since the watch began.
async fn interrupted(watch: &mut Watch) -> bool {
    tokio::select! {
        biased;
        _interrupted = watch.interrupt.recv() => true,
        () = std::future::ready(()) => false,
    }
}

async fn say_waiting(client: &mut pohunek_client::Client, run: &Run<'_>, one: &One) {
    let name = display_name(&one.session);
    let blocked = inspect(client, &one.id)
        .await
        .is_ok_and(|session| session.activity == Some(AgentActivity::Blocked));
    run.say(&if blocked {
        format!(
            "  waiting: the agent of {name} waits for your answer; give it with `pohunek attach \
             {}` (Ctrl-C to stop waiting)",
            run.named(&one.id)
        )
    } else {
        format!("  waiting for the end of the turn of {name} (Ctrl-C to stop waiting)")
    });
}

/// Moves the sessions as their agents come to rest.
async fn carry_out(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    watch: &mut Watch,
    report: &mut Report,
    mut pending: VecDeque<One>,
) {
    let deadline = run
        .args
        .wait_limit
        .or_else(|| (!run.interactive()).then_some(UNATTENDED_WAIT))
        .map(|limit| Instant::now() + limit);
    while !pending.is_empty() {
        let mut progressed = false;
        for _ in 0..pending.len() {
            if interrupted(watch).await {
                not_started(run, report, pending);
                return;
            }
            let Some(mut one) = pending.pop_front() else {
                break;
            };
            let own = one.run(run);
            match attempt(client, watch, &own, &one).await {
                Attempt::Ended(ending) => {
                    progressed = true;
                    let stop = ending.outcome == Outcome::Interrupted;
                    report.add(run, ending);
                    if stop {
                        not_started(run, report, pending);
                        return;
                    }
                }
                Attempt::Busy => {
                    if !one.told {
                        say_waiting(client, &own, &one).await;
                        one.told = true;
                    }
                    pending.push_back(one);
                }
                Attempt::Refused(refused) => {
                    pending.push_front(one);
                    match refused {
                        Refused::Host(text) | Refused::Session(text) => {
                            // Said once; each session is then only named.
                            report.add(run, run.ending(Outcome::Refused, None, text));
                            stay(run, report, pending);
                        }
                        Refused::Lost(error) => lost(run, report, pending, &error.to_string()),
                    }
                    return;
                }
            }
        }
        // Another may have come to rest while one was being moved.
        if progressed || pending.is_empty() {
            continue;
        }
        let changed = next_change(&mut watch.events, &mut watch.interrupt, deadline, &pending);
        match changed.await {
            Err(error) => {
                lost(run, report, pending, &error.to_string());
                return;
            }
            Ok(Waited::Ready) => {}
            Ok(Waited::Interrupted) => {
                not_started(run, report, pending);
                return;
            }
            Ok(Waited::TimedOut) => {
                for one in &pending {
                    let own = one.run(run);
                    let screen = Screen::says(format!(
                        "Not moved, nothing was stopped: the agent of {} did not finish in time.",
                        display_name(&one.session)
                    ))
                    .step("run again when it has", Effect::Move, own.again());
                    report.add(run, own.ending(Outcome::Refused, Some(&one.id), screen));
                }
                return;
            }
            Ok(Waited::Lost) => {
                lost(run, report, pending, "it stopped reporting");
                return;
            }
        }
    }
}

/// Names the sessions that stay because of what was just said.
fn stay(run: &Run<'_>, report: &mut Report, rest: VecDeque<One>) {
    for one in rest {
        let message = format!("Not moved: {} stays here.", display_name(&one.session));
        report.add(run, run.ending(Outcome::Refused, Some(&one.id), message));
    }
}

fn lost(run: &Run<'_>, report: &mut Report, rest: impl IntoIterator<Item = One>, why: &str) {
    for one in rest {
        let own = one.run(run);
        let message = format!(
            "Not moved: {} stays here; this daemon cannot be asked: {why}\n  run again: {}",
            display_name(&one.session),
            own.again()
        );
        report.add(run, own.ending(Outcome::Lost, Some(&one.id), message));
    }
}

/// Waits until something may have changed for one of the `pending` sessions.
async fn next_change(
    events: &mut Subscription,
    interrupt: &mut tokio::signal::unix::Signal,
    deadline: Option<Instant>,
    pending: &VecDeque<One>,
) -> Result<Waited, CliError> {
    loop {
        let next = tokio::select! {
            _interrupted = interrupt.recv() => return Ok(Waited::Interrupted),
            () = until(deadline) => return Ok(Waited::TimedOut),
            next = events.next_event() => next?,
        };
        let Some(received) = next else {
            return Ok(Waited::Lost);
        };
        if may_have_missed(&received) || pending.iter().any(|one| concerns(&received, &one.id)) {
            return Ok(Waited::Ready);
        }
    }
}
