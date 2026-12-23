//! `pohunek session move` and `pohunek session take-back`.
//!
//! The daemon that owns the session carries a move out. This module asks what
//! stands in its way, starts it and follows the session until it runs on the
//! other host or is back here. Every refusal and every end says what to do
//! next, and a question is asked only where work could be lost.

// Rust guideline compliant 2026-06-26

use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;

use pohunek_client::Subscription;
use protocol::{
    event, method, CustodyState, Event, MoveFinding, MoveStep, ProtocolError, Request,
    SessionEvent, SessionId, SessionInfo, SessionListParams, SessionMoveParams, SessionMoveResult,
    SessionTakeBackParams, MOVE_COMMIT_UNANSWERED, MOVE_CONVERSATION_EXPIRED,
};
use tokio::signal::unix::{signal, Signal, SignalKind};

use super::plugin::sanitize;
use super::session::resolve_target_pinned;
use crate::client::{map_client_error, Client, PinnedHost};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::{effective_host, is_local_host, target_host, Target};

/// Exit status of a move the person interrupted while watching it.
const INTERRUPTED: u8 = 130;
const BACKGROUND_WORK: &str = "background_work";
/// Set by the daemon in every session it starts.
const SESSION_ID_ENV: &str = "POHUNEK_SESSION_ID";

/// The `session` subcommands of a move.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum MoveCommand {
    /// Move a session to another host. Inside a session or its worktree the
    /// session need not be named.
    #[command(hide = true)]
    Move {
        /// Host the session moves to, as `pohunek host list` names it.
        #[arg(value_name = "HOST")]
        to: String,
        /// The session, when it is not the one of this directory.
        session: Option<Target>,
        /// Show what the move would meet and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// End the work the agent left running instead of refusing. That work
        /// is not started again.
        #[arg(long)]
        end_background: bool,
    },

    /// Own a moved session again when its other host is gone.
    #[command(hide = true)]
    TakeBack {
        /// Session target: `session-id` or `<host>/<session-id>`.
        target: Target,
        /// Accept without a question that the other copy may still run.
        #[arg(long)]
        yes: bool,
    },
}

impl MoveCommand {
    /// The hosts the command selects: the named session's, or the global
    /// `--host`.
    pub(crate) fn hosts<'a>(&'a self, global: &'a str) -> Vec<&'a str> {
        match self {
            Self::Move {
                session: Some(target),
                ..
            }
            | Self::TakeBack { target, .. } => vec![target_host(target, global)],
            Self::Move { session: None, .. } => vec![global],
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
                dry_run,
                end_background,
            } => {
                let host = effective_host(global, session.as_ref());
                let args = MoveArgs {
                    to,
                    session,
                    dry_run,
                    end_background,
                };
                run_move(&host, paths, args).await
            }
            Self::TakeBack { target, yes } => {
                let host = effective_host(global, Some(&target));
                run_take_back(&host, paths, &target, yes).await
            }
        }
    }
}

/// What `session move` was asked.
#[derive(Debug)]
struct MoveArgs {
    /// Host the session moves to.
    to: String,
    /// The session; inferred when absent.
    session: Option<Target>,
    dry_run: bool,
    end_background: bool,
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
}

/// The events of the daemon and the person's Ctrl-C, both taken from before
/// the move starts.
struct Watch {
    events: Subscription,
    interrupt: Signal,
}

impl Watch {
    async fn start(run: &Run<'_>) -> Result<Self, CliError> {
        // Ctrl-C leaves the watching and not the move, which needs a sentence.
        let interrupt = signal(SignalKind::interrupt()).map_err(CliError::Io)?;
        Ok(Self {
            events: subscribe(run).await?,
            interrupt,
        })
    }
}

/// Where the command runs and what it repeats in the commands it suggests.
struct Run<'a> {
    host: &'a str,
    paths: &'a Paths,
    args: &'a MoveArgs,
}

impl Run<'_> {
    /// `pohunek` as the person has to call it to reach the same daemon.
    fn pohunek(&self) -> String {
        if is_local_host(self.host) {
            "pohunek".to_owned()
        } else {
            format!("pohunek --host {}", self.host)
        }
    }

    /// The command that was given, to run again.
    fn again(&self) -> String {
        let session = self
            .args
            .session
            .as_ref()
            .map_or_else(String::new, |session| format!(" {}", session.session_id));
        format!("{} session move {}{session}", self.pohunek(), self.args.to)
    }

    async fn connect(&self) -> Result<pohunek_client::Client, CliError> {
        Ok(Client::connect(self.host, self.paths).await?.into_sdk())
    }
}

/// Moves a session to another host and watches it arrive.
async fn run_move(host: &str, paths: &Paths, args: MoveArgs) -> Result<ExitCode, CliError> {
    let run = Run {
        host,
        paths,
        args: &args,
    };
    let mut client = run.connect().await?;
    let id = match session_of(&run, &mut client).await? {
        Ok(id) => id,
        Err(refusal) => {
            eprintln!("{refusal}");
            return Ok(ExitCode::FAILURE);
        }
    };
    let session = inspect(&mut client, &id).await?;
    let name = display_name(&session);

    if moving_to(&session, &args.to) {
        println!("A move of {name} to {} is running; following it.", args.to);
        let watch = Watch::start(&run).await?;
        // The move may have come to its end before the watch began.
        let settled = end_of(&inspect(&mut client, &id).await?);
        let live = !session.state.is_terminal();
        return follow(&run, &mut client, watch, &id, live, settled).await;
    }

    let mut end_background = args.end_background;
    let mut plan = match ask(&mut client, &run, &id, true, end_background).await? {
        Ok(plan) => plan,
        Err(refusal) => {
            eprintln!("{refusal}");
            return Ok(ExitCode::FAILURE);
        }
    };
    if !args.dry_run && !end_background && only_background(&plan.blockers) && asks(&plan, &args.to)?
    {
        end_background = true;
        plan = match ask(&mut client, &run, &id, true, end_background).await? {
            Ok(plan) => plan,
            Err(refusal) => {
                eprintln!("{refusal}");
                return Ok(ExitCode::FAILURE);
            }
        };
    }
    if !plan.blockers.is_empty() {
        eprintln!("{}", refused(&run, &name, &plan.blockers));
        return Ok(ExitCode::FAILURE);
    }
    let verb = if args.dry_run { "Would move" } else { "Moving" };
    println!(
        "{verb} {name} ({}) to {}.",
        sanitize(&session.agent),
        args.to
    );
    for warning in &plan.warnings {
        println!("  note: {}", line(warning, &args.to));
    }
    if args.dry_run {
        return Ok(ExitCode::SUCCESS);
    }
    let live = !session.state.is_terminal();
    // Watched first, so no step of the move and no interrupt is missed.
    let watch = Watch::start(&run).await?;
    match ask(&mut client, &run, &id, false, end_background).await? {
        Ok(_started) => follow(&run, &mut client, watch, &id, live, None).await,
        Err(refusal) => {
            eprintln!("{refusal}");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Takes back a session whose other host is gone.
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
    if !yes {
        let question = "Take this session back? A copy on the other host may keep running until \
                        that host is reached again, and what was done there is not included.";
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "Not taken back, nothing changed. {question}\n  To accept that, run: pohunek \
                 session take-back {} --yes",
                id.0
            );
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
        .map_err(map_client_error)?;
    println!("{}", taken_back(&taken.session));
    Ok(ExitCode::SUCCESS)
}

/// What the person can do with the session they own again.
fn taken_back(session: &SessionInfo) -> String {
    let name = display_name(session);
    let expired = session
        .custody
        .as_ref()
        .is_some_and(|custody| custody.reason.as_deref() == Some(MOVE_CONVERSATION_EXPIRED));
    if expired {
        format!(
            "{name} is owned by this host again, but its conversation here expired.\n  start a \
             new session in its worktree: pohunek session new --agent {} --cwd {}",
            sanitize(&session.agent),
            sanitize(&session.cwd.display().to_string())
        )
    } else {
        format!(
            "{name} is owned by this host again. Resume it with: pohunek session resume {}",
            session.id.0
        )
    }
}

/// The session the command names, or the one it was run for: the session it
/// runs inside, else the one whose worktree holds the current directory.
async fn session_of(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
) -> Result<Result<SessionId, String>, CliError> {
    if let Some(given) = &run.args.session {
        let pinned = PinnedHost::resolve(run.host).await?;
        let resolved = resolve_target_pinned(&pinned, run.paths, given).await?;
        return Ok(Ok(SessionId(resolved.session_id)));
    }
    let name_it = format!(
        "  name it: {} session move {} <session>",
        run.pohunek(),
        run.args.to
    );
    if !is_local_host(run.host) {
        return Ok(Err(format!(
            "Not moved: which session of {} is meant cannot be told from here.\n{name_it}",
            run.host
        )));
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
        (None, _) => Ok(Err(format!(
            "Not moved: no session works in this directory.\n{name_it}"
        ))),
        (Some(last), more) => {
            let names: Vec<String> = more
                .iter()
                .copied()
                .chain([last])
                .map(|session| format!("    {}  {}", session.id.0, display_name(session)))
                .collect();
            Ok(Err(format!(
                "Not moved: several sessions work in this directory:\n{}\n{name_it}",
                names.join("\n")
            )))
        }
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
    let request = Request::new(
        super::request_id(method::SUBSCRIBE),
        method::SUBSCRIBE,
        serde_json::Value::Null,
    )
    .map_err(pohunek_client::ClientError::from)?;
    Ok(run.connect().await?.subscribe(&request).await?)
}

/// Sends `session.move`. A refusal the person can act on is its text.
async fn ask(
    client: &mut pohunek_client::Client,
    run: &Run<'_>,
    id: &SessionId,
    plan_only: bool,
    end_background: bool,
) -> Result<Result<SessionMoveResult, String>, CliError> {
    let answered = client
        .call::<method::SessionMove>(SessionMoveParams {
            session_id: id.clone(),
            to: run.args.to.clone(),
            plan_only,
            end_background,
        })
        .await;
    match answered.map_err(map_client_error) {
        Ok(result) => Ok(Ok(result)),
        Err(CliError::Protocol(error)) => match refusal(run, &error).await {
            Some(text) => Ok(Err(text)),
            None => Err(CliError::Protocol(error)),
        },
        Err(other) => Err(other),
    }
}

async fn refusal(run: &Run<'_>, error: &ProtocolError) -> Option<String> {
    let (to, pohunek) = (&run.args.to, run.pohunek());
    let text = match error.code.as_str() {
        "move_peer_not_allowed" => {
            let own = super::move_hosts::own_name(None)
                .await
                .unwrap_or_else(|| "<this host>".to_owned());
            format!(
                "Not moved, nothing changed: {to} is not a move target yet.\n  here: {pohunek} \
                 move allow-to {to}\n  on {to}: pohunek move allow-from {own}\n  then: {}",
                run.again()
            )
        }
        "move_peer_unreachable" => format!(
            "Not moved, nothing changed: {to} does not answer.\n  check that it is on and runs \
             pohunek, then: {}",
            run.again()
        ),
        "session_move_unsupported" => {
            "Not moved, nothing changed: this daemon does not move sessions; update pohunek."
                .to_owned()
        }
        "move_blocked" => format!(
            "Not moved: the session changed while the move was being started.\n  run: {}",
            run.again()
        ),
        _ => return None,
    };
    Some(text)
}

fn only_background(blockers: &[MoveFinding]) -> bool {
    !blockers.is_empty()
        && blockers
            .iter()
            .all(|blocker| blocker.code == BACKGROUND_WORK)
}

/// Asks whether the work left running may end. Without a terminal nobody can
/// be asked, and the refusal names the option instead.
fn asks(plan: &SessionMoveResult, to: &str) -> Result<bool, CliError> {
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    let mut question = String::from("Work left running would be lost:\n");
    for blocker in &plan.blockers {
        question.push_str("  - ");
        question.push_str(&line(blocker, to));
        question.push('\n');
    }
    question.push_str("End it and move? [y/N] ");
    confirmed(&question)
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
fn line(finding: &MoveFinding, to: &str) -> String {
    let detail = sanitize(&finding.detail).replace("<host>", to);
    if finding.on_target {
        format!("on {to}: {detail}")
    } else {
        detail
    }
}

fn refused(run: &Run<'_>, name: &str, blockers: &[MoveFinding]) -> String {
    let mut text = format!("Not moved, nothing changed: {name} stays here.");
    for blocker in blockers {
        text.push_str("\n  - ");
        text.push_str(&line(blocker, &run.args.to));
    }
    if blockers
        .iter()
        .any(|blocker| blocker.code == BACKGROUND_WORK)
    {
        text.push_str("\n  to end that work with the move: ");
        text.push_str(&run.again());
        text.push_str(" --end-background");
    }
    text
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
        ) && custody
            .peer
            .as_ref()
            .is_some_and(|peer| peer.label.eq_ignore_ascii_case(to) || peer.host_id == to)
    })
}

/// How the move stands by `session`; `None` while it runs.
fn end_of(session: &SessionInfo) -> Option<End> {
    let custody = session.custody.as_ref()?;
    match custody.state {
        CustodyState::Away => Some(End::Moved),
        CustodyState::Releasing if custody.reason.as_deref() == Some(MOVE_COMMIT_UNANSWERED) => {
            Some(End::Unknown)
        }
        CustodyState::Owner if custody.move_step == Some(MoveStep::RolledBack) => {
            Some(End::StayedHere(custody.reason.clone().unwrap_or_default()))
        }
        _ => None,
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

/// The session `id` as `received` reports it.
fn updated(received: &Event, id: &SessionId) -> Option<SessionEvent> {
    (received.event() == event::SESSION_UPDATED)
        .then(|| serde_json::from_value::<SessionEvent>(received.payload().clone()).ok())
        .flatten()
        .filter(|updated| updated.session.id == *id)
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

/// Watches the move until it ends. `live` says whether an agent ran when it
/// started.
async fn follow(
    run: &Run<'_>,
    client: &mut pohunek_client::Client,
    mut watch: Watch,
    id: &SessionId,
    live: bool,
    settled: Option<End>,
) -> Result<ExitCode, CliError> {
    let mut shown = None;
    let mut show = |session: &SessionInfo| {
        let step = step_line(session);
        if step.is_some() && step != shown {
            shown = step;
            println!("  {}", step.unwrap_or_default());
        }
    };
    let end = loop {
        if settled.is_some() {
            break settled;
        }
        let next = tokio::select! {
            _interrupted = watch.interrupt.recv() => {
                println!(
                    "\nThe move goes on without this terminal.\n  see how it ends: {} session \
                     inspect {}",
                    run.pohunek(),
                    id.0
                );
                return Ok(ExitCode::from(INTERRUPTED));
            }
            next = watch.events.next_event() => next?,
        };
        let Some(received) = next else {
            // The daemon ended the stream; its record says where the move is.
            break end_of(&inspect(client, id).await?);
        };
        // An event may have been dropped; the record still says where the
        // move is.
        if may_have_missed(&received) {
            if let Some(end) = end_of(&inspect(client, id).await?) {
                break Some(end);
            }
            continue;
        }
        let Some(updated) = updated(&received, id) else {
            continue;
        };
        show(&updated.session);
        if end_of(&updated.session).is_some() {
            // An event can be older than the move; the record is not.
            if let Some(end) = end_of(&inspect(client, id).await?) {
                break Some(end);
            }
        }
    };
    let to = &run.args.to;
    match end {
        Some(End::Moved) => Ok(tokio::select! {
            _interrupted = watch.interrupt.recv() => {
                println!(
                    "\n{to} owns the session.\n  see how its start ends: pohunek --host {to} \
                     session inspect {}",
                    id.0
                );
                ExitCode::from(INTERRUPTED)
            }
            code = arrived(run, id, live) => code,
        }),
        Some(End::StayedHere(reason)) => {
            let why = match reason.as_str() {
                "move_peer_unreachable" => format!("{to} stopped answering"),
                "session_not_idle" => "the agent started working again".to_owned(),
                "background_work" => "the agent started work in the background".to_owned(),
                "move_staging_failed" => format!("{to} could not take the content"),
                other => format!("it failed ({})", sanitize(other)),
            };
            let agent = if live {
                " Its agent is being started again."
            } else {
                ""
            };
            eprintln!(
                "Not moved: {why}. The session stays here.{agent}\n  run again: {}",
                run.again()
            );
            Ok(ExitCode::FAILURE)
        }
        Some(End::Unknown) => {
            eprintln!(
                "Not known yet whether {to} took the session: it did not answer.\n  The session \
                 is paused here and settles by itself once {to} answers. Nothing to do.\n  Only \
                 if {to} is gone for good: {} session take-back {}",
                run.pohunek(),
                id.0
            );
            Ok(ExitCode::FAILURE)
        }
        None => {
            eprintln!(
                "The daemon stopped reporting; the move goes on there.\n  see how it ends: {} \
                 session inspect {}",
                run.pohunek(),
                id.0
            );
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Reports whether the session, now owned by the target, runs there.
async fn arrived(run: &Run<'_>, id: &SessionId, live: bool) -> ExitCode {
    let to = &run.args.to;
    let look = format!("pohunek --host {to} session inspect {}", id.0);
    if !live {
        println!(
            "Moved. {to} owns the session.\n  resume it there: pohunek --host {to} session resume \
             {}",
            id.0
        );
        return ExitCode::SUCCESS;
    }
    match started_on(run, id).await {
        Ok(Some(MoveStep::Running)) => {
            println!(
                "Moved. The agent runs on {to}: pohunek attach {to}/{}",
                id.0
            );
            ExitCode::SUCCESS
        }
        Ok(Some(MoveStep::NeedsAttention)) => {
            println!(
                "Moved. The agent on {to} waits for you: pohunek attach {to}/{}",
                id.0
            );
            ExitCode::SUCCESS
        }
        Ok(Some(MoveStep::StartFailed)) => {
            eprintln!(
                "Moved, but the agent did not start on {to}. The session is there.\n  see why: \
                 {look}"
            );
            ExitCode::FAILURE
        }
        Ok(_) | Err(_) => {
            eprintln!(
                "Moved: {to} owns the session, but its start cannot be seen from here.\n  look: \
                 {look}"
            );
            ExitCode::FAILURE
        }
    }
}

/// The step the start of the session ends at on the target.
async fn started_on(run: &Run<'_>, id: &SessionId) -> Result<Option<MoveStep>, CliError> {
    let there = Run {
        host: &run.args.to,
        ..*run
    };
    let mut subscription = subscribe(&there).await?;
    let mut client = there.connect().await?;
    let settled = |session: &SessionInfo| {
        session
            .custody
            .as_ref()
            .and_then(|custody| custody.move_step)
            .filter(|step| {
                matches!(
                    step,
                    MoveStep::Running | MoveStep::NeedsAttention | MoveStep::StartFailed
                )
            })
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
