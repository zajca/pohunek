//! Labels of `session inspect` fields that carry a structure of their own.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::session::format_age;
use serde::Serialize;

use protocol::{
    method, CustodyState, MoveSituation, PreparedSession, ProtocolError, SessionInfo,
    SessionListParams,
};

use super::plugin::sanitize;
use crate::client::{Client, PinnedHost};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::{is_local_host, Target};

/// The ownership row: the current owner's label and how many clients are
/// attached to the session, as the daemon reported the view.
pub(super) fn attach_ownership_label(
    ownership: Option<&protocol::SessionAttachOwnership>,
) -> String {
    let Some(ownership) = ownership else {
        return "<none>".to_owned();
    };
    let clients = ownership.clients.len();
    match ownership.owner.as_ref() {
        Some(owner) => format!(
            "{} ({clients} attached)",
            owner.client_label.as_deref().unwrap_or("<unlabelled>")
        ),
        None => format!("none ({clients} attached)"),
    }
}

/// How many moved sessions a list explains before it only counts them.
const EXPLAINED: usize = 3;

/// The name a command can use for session `id`: its name when no other of
/// `sessions` has it and a shell takes it as one word, the id otherwise.
pub(super) fn called<'a>(
    id: &str,
    sessions: impl Iterator<Item = (&'a str, Option<&'a str>)> + Clone,
) -> String {
    let plain = |name: &&str| {
        !name.is_empty()
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    sessions
        .clone()
        .find(|(other, _)| *other == id)
        .and_then(|(_, name)| name)
        .filter(plain)
        .filter(|name| sessions.filter(|(_, other)| *other == Some(*name)).count() == 1)
        .unwrap_or(id)
        .to_owned()
}

/// [`called`] among the sessions of one host.
pub(super) fn called_in(id: &str, sessions: &[SessionInfo]) -> String {
    called(
        id,
        sessions
            .iter()
            .map(|session| (session.id.0.as_str(), session.name.as_deref())),
    )
}

/// How a command for another host names a session: by the name stored here.
pub(super) fn stored_name(info: &SessionInfo) -> String {
    called_in(&info.id.0, std::slice::from_ref(info))
}

/// What a person needs to know about a session another host has a part in.
#[derive(Debug)]
pub(super) struct Note {
    /// Something only the person can settle.
    pub(super) decision: bool,
    /// What happened.
    pub(super) sentence: String,
    /// What the person can do about it.
    pub(super) choices: Vec<Choice>,
}

/// What running a command does, as `--json` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Effect {
    /// Shows the session and changes nothing.
    Inspect,
    /// Opens the session.
    Open,
    /// The copy the command is run on becomes the session; the other one is
    /// stopped and kept.
    KeepThisCopy,
    /// The copy on the other host becomes the session; this one is stopped and
    /// kept.
    KeepOtherCopy,
    /// Deletes a copy that holds work nothing else has.
    DeleteNewerWork,
    /// Stops saying that another host has newer work; nothing is deleted.
    DismissNote,
    /// Says what a take-over would do and changes nothing.
    PlanTakeOver,
    /// Starts the session here from the state sent ahead.
    TakeOver,
    /// Moves the session here with everything it holds.
    MoveHere,
    /// Run on the owner of a session, so that it sends ahead to this host.
    AllowPrepare,
    /// Moves the session to the host the command names.
    Move,
    /// Moves it and ends the work the agent left running.
    MoveEndingBackground,
    /// Moves it, waiting longer for the agent.
    MoveWaitingLonger,
    /// The owner approves a move the session asked for.
    ApproveMove,
    /// Withdraws a move that has not started.
    CancelRequest,
    /// Starts the stopped session again.
    Resume,
    /// Lets sessions of this host move to the named one.
    AllowTarget,
    /// Accepts sessions of the named host.
    AllowSource,
}

/// A command that goes on from a result.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Step {
    /// The command, as it is typed.
    pub(super) command: String,
    /// What it does.
    pub(super) effect: Effect,
    /// The same for a person.
    pub(super) description: String,
}

impl Step {
    pub(super) fn new(command: String, effect: Effect, description: impl Into<String>) -> Self {
        Self {
            command,
            effect,
            description: description.into(),
        }
    }
}

/// One thing to do about a [`Note`].
#[derive(Debug)]
pub(super) struct Choice {
    /// What it is for.
    label: String,
    /// The command that does it, as it is typed.
    command: String,
    effect: Effect,
    /// What becomes of the copy that is not kept.
    consequence: Option<String>,
}

impl Choice {
    fn new(label: impl Into<String>, command: String, effect: Effect) -> Self {
        Self {
            label: label.into(),
            command,
            effect,
            consequence: None,
        }
    }

    fn with_consequence(mut self, consequence: impl Into<String>) -> Self {
        self.consequence = Some(consequence.into());
        self
    }

    pub(super) fn step(&self) -> Step {
        let description = self.consequence.as_ref().map_or_else(
            || self.label.clone(),
            |consequence| format!("{}; {consequence}", self.label),
        );
        Step::new(self.command.clone(), self.effect, description)
    }
}

impl Note {
    fn line(sentence: String) -> Self {
        Self {
            decision: false,
            sentence,
            choices: Vec::new(),
        }
    }

    fn choice(sentence: String, choices: Vec<Choice>) -> Self {
        Self {
            decision: true,
            sentence,
            choices,
        }
    }

    /// The sentence with its choices below it.
    pub(super) fn text(&self) -> String {
        let mut text = self.sentence.clone();
        for choice in &self.choices {
            let _ = write!(text, "\n  {}: {}", choice.label, choice.command);
            if let Some(consequence) = &choice.consequence {
                let _ = write!(text, "   ({consequence})");
            }
        }
        text
    }
}

/// The note of a session two hosts claim.
fn contested(
    info: &SessionInfo,
    name: &str,
    peer: &str,
    here: &str,
    there: &str,
    pohunek: &str,
) -> Note {
    let remote = format!("pohunek --host {peer}");
    Note::choice(
        if info.state.is_terminal() {
            format!(
                "{name} was started on two hosts, here and on {peer}. Its agent does not \
                 run here."
            )
        } else {
            format!("{name} runs on two hosts, here and on {peer}.")
        },
        vec![
            Choice::new(
                "keep this one",
                format!("{pohunek} session take-back {here}"),
                Effect::KeepThisCopy,
            )
            .with_consequence(format!("the copy on {peer} is stopped and kept")),
            Choice::new(
                format!("keep the one on {peer}"),
                format!("{remote} session take-back {there}"),
                Effect::KeepOtherCopy,
            )
            .with_consequence("the copy here is stopped and kept"),
        ],
    )
}

/// The note of `info`, `None` for a session that is simply here. `here` and
/// `there` name it in commands for this host and for the other one.
pub(super) fn moved_note(
    info: &SessionInfo,
    here: &str,
    there: &str,
    pohunek: &str,
) -> Option<Note> {
    let custody = info.custody.as_ref()?;
    let peer = custody
        .peer
        .as_ref()
        .map_or_else(|| "another host".to_owned(), |peer| sanitize(&peer.label));
    let name = sanitize(info.name.as_deref().unwrap_or(&info.id.0));
    let remote = format!("pohunek --host {peer}");
    let runs_there = || {
        Note::line(format!(
            "{name} runs on {peer}: pohunek attach {peer}/{there}"
        ))
    };
    if custody.state == CustodyState::Unknown {
        return Some(Note::line(format!(
            "{name} is handled by a newer pohunek; update this one."
        )));
    }
    let note = match custody.situation? {
        MoveSituation::NewerWorkOnPeer => Note::choice(
            format!(
                "{name} here started from an older state than {peer} has. The newer work is on \
                 {peer}, stopped and kept. Nothing has to be done to keep this one."
            ),
            vec![
                Choice::new(
                    "stop showing this",
                    format!("{pohunek} session keep {here}"),
                    Effect::DismissNote,
                )
                .with_consequence("nothing is deleted"),
                Choice::new(
                    "see the newer work",
                    format!("{remote} session inspect {there}"),
                    Effect::Inspect,
                ),
                Choice::new(
                    "go back to it",
                    format!("{remote} session take-back {there}"),
                    Effect::KeepOtherCopy,
                )
                .with_consequence("the copy here is stopped and kept"),
                // The id: a deletion must not follow a name that moved on.
                Choice::new(
                    "when the newer work is not needed",
                    format!("{remote} session rm {}", info.id.0),
                    Effect::DeleteNewerWork,
                )
                .with_consequence(format!("deletes the copy on {peer} and that work")),
            ],
        ),
        MoveSituation::MovesAfterTurn => {
            Note::line(format!("{name} moves to {peer} when its turn ends."))
        }
        MoveSituation::Moving => Note::line(format!(
            "{name} is moving to {peer}; it is paused here until that is done."
        )),
        MoveSituation::AwaitingTarget => Note::line(format!(
            "{name} is moving to {peer}, which has not answered yet; this settles by itself."
        )),
        MoveSituation::NewerWorkHere => Note::choice(
            format!(
                "{name} runs on {peer} from an older state. The newer work is here, stopped \
                     and kept."
            ),
            vec![
                Choice::new(
                    "keep this one",
                    format!("{pohunek} session take-back {here}"),
                    Effect::KeepThisCopy,
                )
                .with_consequence(format!("the copy on {peer} is stopped and kept")),
                Choice::new(
                    "drop this one",
                    format!("{pohunek} session rm {here}"),
                    Effect::DeleteNewerWork,
                )
                .with_consequence("deletes this copy and its newer work"),
            ],
        ),
        MoveSituation::MovedAway => runs_there(),
        MoveSituation::TwoHosts => contested(info, &name, &peer, here, there, pohunek),
        MoveSituation::Unknown => return None,
    };
    Some(note)
}

/// The notes of `listed` under a list: what needs the person first, and past
/// the first few only a count unless `all` of them are asked for. `sessions`
/// is every session of this host, `host` how the person reaches it.
fn moved_report(
    listed: &[SessionInfo],
    sessions: &[SessionInfo],
    pohunek: &str,
    all: bool,
) -> String {
    let mut moved: Vec<(&SessionInfo, bool)> = listed
        .iter()
        .filter_map(|info| Some((info, moved_note(info, "", "", "")?.decision)))
        .collect();
    moved.sort_by_key(|(_, decision)| !decision);
    let shown = if all {
        moved.len()
    } else {
        moved.len().min(EXPLAINED)
    };
    let mut text = String::new();
    for (info, _) in &moved[..shown] {
        let here = called_in(&info.id.0, sessions);
        if let Some(note) = moved_note(info, &here, &stored_name(info), pohunek) {
            let _ = writeln!(text, "{}", note.text());
        }
    }
    if moved.len() > shown {
        let _ = writeln!(
            text,
            "and {} more moved sessions: {pohunek} session list --moved",
            moved.len() - shown
        );
    }
    text
}

/// The sessions of `host`; none when it cannot be asked.
pub(super) async fn sessions_of(host: &str, paths: &Paths) -> Vec<SessionInfo> {
    let Ok(mut client) = Client::connect_read(host, paths).await else {
        return Vec::new();
    };
    client
        .session_list(SessionListParams::default())
        .await
        .unwrap_or_default()
}

/// How long ago `seconds` is, in words.
pub(super) fn ago(seconds: u64) -> String {
    let counted = |count: u64, unit: &str| {
        let plural = if count == 1 { "" } else { "s" };
        format!("{count} {unit}{plural} ago")
    };
    match seconds {
        0..=59 => "less than a minute ago".to_owned(),
        60..=3599 => counted(seconds / 60, "minute"),
        3600..=86_399 => counted(seconds / 3600, "hour"),
        _ => counted(seconds / 86_400, "day"),
    }
}

/// What was sent ahead to this host, one line each; past the first few only a
/// count.
fn prepared_report(prepared: &[PreparedSession]) -> String {
    let mut text = String::new();
    for one in prepared.iter().take(EXPLAINED) {
        let peer = sanitize(&one.peer.label);
        let name = sanitize(one.name.as_deref().unwrap_or(&one.session_id.0));
        let _ = writeln!(
            text,
            "{name} was sent ahead by {peer} {}. If {peer} is gone: pohunek session take-over {}",
            ago(one.age_seconds),
            called(
                &one.session_id.0,
                prepared
                    .iter()
                    .map(|one| (one.session_id.0.as_str(), one.name.as_deref())),
            ),
        );
    }
    if prepared.len() > EXPLAINED {
        let _ = writeln!(
            text,
            "and {} more sent ahead: pohunek session take-over",
            prepared.len() - EXPLAINED
        );
    }
    text
}

/// What was sent ahead of a move: how old the state the other host holds is,
/// which host, and why nothing more is sent.
pub(super) fn preparation_label(info: &SessionInfo, now_ms: u64) -> String {
    let Some(preparation) = info.preparation.as_ref() else {
        return "<none>".to_owned();
    };
    let age = preparation
        .prepared_at
        .as_deref()
        .and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok())
        .and_then(|at| u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok())
        .map_or_else(
            || "nothing".to_owned(),
            |at| format_age(now_ms.saturating_sub(at)),
        );
    let mut label = format!("{age} on {}", sanitize(&preparation.peer.label));
    if let Some(paused) = &preparation.paused {
        let _ = write!(label, " paused={}", sanitize(paused));
    }
    label
}

/// `pohunek` as the person has to call it to reach `host`.
fn pohunek_of(host: &str) -> String {
    if is_local_host(host) {
        "pohunek".to_owned()
    } else {
        format!("pohunek --host {host}")
    }
}

/// What `session list` says below its table: the moved sessions among
/// `listed`, and on this machine what was sent ahead to it.
pub(super) async fn print_list_notes(
    client: &mut Client,
    host: &str,
    listed: &[SessionInfo],
    filtered: bool,
) -> Result<(), CliError> {
    // Names in commands are unique among all sessions, not the listed ones.
    let every = if filtered {
        client.session_list(SessionListParams::default()).await?
    } else {
        listed.to_vec()
    };
    let notes = moved_report(listed, &every, &pohunek_of(host), false);
    print!("{notes}");
    if is_local_host(host) {
        // A daemon that cannot say leaves the list without it.
        if let Ok(prepared) = client.call::<method::SessionPrepared>(()).await {
            print!("{}", prepared_report(&prepared.sessions));
        }
    }
    Ok(())
}

/// The note below `session inspect`.
pub(super) async fn print_inspect_note(
    client: &mut Client,
    info: &SessionInfo,
) -> Result<(), CliError> {
    if moved_note(info, "", "", "").is_none() {
        return Ok(());
    }
    let every = client.session_list(SessionListParams::default()).await?;
    let here = called_in(&info.id.0, &every);
    if let Some(note) = moved_note(info, &here, &stored_name(info), "pohunek") {
        println!("{}", note.text());
    }
    Ok(())
}

/// `session list --moved`: what there is to say about every session another
/// host has a part in.
pub(crate) async fn run_list_moved(host: &str, paths: &Paths) -> Result<(), CliError> {
    let mut client = Client::connect_read(host, paths).await?;
    let sessions = client.session_list(SessionListParams::default()).await?;
    let notes = moved_report(&sessions, &sessions, &pohunek_of(host), true);
    if notes.is_empty() {
        println!("No session has moved.");
    } else {
        print!("{notes}");
    }
    Ok(())
}

/// Whether the person accepts the loss the daemon refused a removal over; what
/// to do without that has been said otherwise. `host` is where the copy is,
/// `yes` the consent given on the command line.
pub(super) fn accept_loss(
    refused: &ProtocolError,
    host: &PinnedHost,
    target: &Target,
    yes: bool,
    json: bool,
) -> Result<bool, CliError> {
    if yes {
        return Ok(true);
    }
    let lost = format!("{}.", sanitize(&refused.msg));
    if !json && std::io::stdin().is_terminal() {
        print!("{lost} Remove it and lose that work? [y/N] ");
        std::io::stdout().flush().map_err(CliError::Io)?;
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .map_err(CliError::Io)?;
        let agreed = matches!(answer.trim(), "y" | "Y" | "yes");
        if !agreed {
            println!("Nothing changed.");
        }
        return Ok(agreed);
    }
    let command = format!(
        "{} session rm {} --yes",
        pohunek_of(host.label()),
        target.session_id
    );
    let message = format!("Not removed. {lost}\n  to remove it anyway: {command}");
    if json {
        let refusal = serde_json::json!({
            "outcome": "confirm_needed",
            "code": refused.code,
            "message": message,
            "commands": [Step::new(command, Effect::DeleteNewerWork, "remove it anyway")],
        });
        print!("{}", crate::commands::render_json(&refusal)?);
    } else {
        eprintln!("{message}");
    }
    Ok(false)
}

/// The daemon's refusal to remove newer work that only this copy holds.
pub(super) fn newer_work_refusal(error: &CliError) -> Option<&ProtocolError> {
    let (CliError::Protocol(refused)
    | CliError::Client(pohunek_client::ClientError::RemoteProtocol {
        source: refused, ..
    })) = error
    else {
        return None;
    };
    (refused.code == "session_remove_newer_work").then_some(refused)
}

/// What a command tells: what happened and what can be done next, in the order
/// it is read. The text and the `commands` of `--json` are both rendered from
/// it.
#[derive(Debug, Clone, Default)]
pub(super) struct Screen {
    parts: Vec<Part>,
}

#[derive(Debug, Clone)]
enum Part {
    /// Words.
    Says(String),
    /// A step on a line of its own, below a sentence.
    Below(Step),
    /// A step that ends the line its label begins.
    Line(Step),
}

impl Screen {
    /// Words and nothing to do about them.
    pub(super) fn says(words: impl Into<String>) -> Self {
        Self::default().say(words)
    }

    /// Adds `words` on lines of their own.
    pub(super) fn say(mut self, words: impl Into<String>) -> Self {
        self.parts.push(Part::Says(words.into()));
        self
    }

    /// Adds `  label: command`.
    pub(super) fn step(
        mut self,
        label: impl Into<String>,
        effect: Effect,
        command: String,
    ) -> Self {
        self.parts
            .push(Part::Below(Step::new(command, effect, label)));
        self
    }

    /// Adds `label: command` as a line that is not indented.
    pub(super) fn line(
        mut self,
        label: impl Into<String>,
        effect: Effect,
        command: String,
    ) -> Self {
        self.parts
            .push(Part::Line(Step::new(command, effect, label)));
        self
    }

    /// What the person reads.
    pub(super) fn text(&self) -> String {
        let lines: Vec<String> = self
            .parts
            .iter()
            .map(|part| match part {
                Part::Says(words) => words.clone(),
                Part::Below(step) => format!("  {}: {}", step.description, step.command),
                Part::Line(step) => format!("{}: {}", step.description, step.command),
            })
            .collect();
        lines.join("\n")
    }

    /// The commands the text names.
    pub(super) fn steps(&self) -> Vec<Step> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Says(_) => None,
                Part::Below(step) | Part::Line(step) => Some(step.clone()),
            })
            .collect()
    }
}

impl From<String> for Screen {
    fn from(words: String) -> Self {
        Self::says(words)
    }
}
