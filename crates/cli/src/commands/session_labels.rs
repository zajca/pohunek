//! Labels of `session inspect` fields that carry a structure of their own.

// Rust guideline compliant 2026-06-26

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::session::format_age;
use protocol::{
    method, CustodyState, MoveStep, PreparedSession, SessionInfo, SessionListParams,
    MOVE_NEWER_WORK_HERE,
};

use super::plugin::sanitize;
use crate::client::Client;
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::is_local_host;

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

/// One thing to do about a [`Note`].
#[derive(Debug)]
pub(super) struct Choice {
    /// What it is for.
    label: String,
    /// The command that does it, as it is typed.
    pub(super) command: String,
    /// What becomes of the copy that is not kept.
    effect: Option<String>,
}

impl Choice {
    fn new(label: impl Into<String>, command: String) -> Self {
        Self {
            label: label.into(),
            command,
            effect: None,
        }
    }

    fn with_effect(mut self, effect: impl Into<String>) -> Self {
        self.effect = Some(effect.into());
        self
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
            if let Some(effect) = &choice.effect {
                let _ = write!(text, "   ({effect})");
            }
        }
        text
    }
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
    let note = match custody.state {
        CustodyState::Owner if custody.newer_work_on_peer => Note::choice(
            format!(
                "{name} here started from an older state than {peer} has. The newer work is on \
                 {peer}, stopped and kept."
            ),
            vec![
                Choice::new("see it", format!("{remote} session inspect {there}")),
                Choice::new(
                    "go back to it",
                    format!("{remote} session take-back {there}"),
                )
                .with_effect("the copy here is stopped and kept"),
                Choice::new("keep this one", format!("{remote} session rm {there}"))
                    .with_effect(format!("deletes the copy on {peer} and its newer work")),
            ],
        ),
        CustodyState::Owner => match custody.move_step {
            Some(MoveStep::Requested | MoveStep::Waiting) => {
                Note::line(format!("{name} moves to {peer} when its turn ends."))
            }
            _ => return None,
        },
        CustodyState::Fenced => Note::line(format!(
            "{name} is moving to {peer}; it is paused here until that is done."
        )),
        CustodyState::Releasing => Note::line(format!(
            "{name} is moving to {peer}, which has not answered yet; this settles by itself."
        )),
        CustodyState::Superseded if custody.reason.as_deref() == Some(MOVE_NEWER_WORK_HERE) => {
            Note::choice(
                format!(
                    "{name} runs on {peer} from an older state. The newer work is here, stopped \
                     and kept."
                ),
                vec![
                    Choice::new(
                        "keep this one",
                        format!("{pohunek} session take-back {here}"),
                    )
                    .with_effect(format!("the copy on {peer} is stopped and kept")),
                    Choice::new("drop this one", format!("{pohunek} session rm {here}"))
                        .with_effect("deletes this copy and its newer work"),
                ],
            )
        }
        CustodyState::Away | CustodyState::Superseded => runs_there(),
        CustodyState::Conflict => Note::choice(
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
                )
                .with_effect(format!("the copy on {peer} is stopped and kept")),
                Choice::new(
                    format!("keep the one on {peer}"),
                    format!("{remote} session take-back {there}"),
                )
                .with_effect("the copy here is stopped and kept"),
            ],
        ),
        CustodyState::Unknown => Note::line(format!(
            "{name} is handled by a newer pohunek; update this one."
        )),
    };
    Some(note)
}

/// The notes of `listed` under a list: what needs the person first, and past
/// the first few only a count unless `all` of them are asked for. `sessions`
/// is every session of this host, `host` how the person reaches it.
async fn moved_report(
    paths: &Paths,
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
    let peer_of = |info: &SessionInfo| {
        let custody = info.custody.as_ref()?;
        Some(sanitize(&custody.peer.as_ref()?.label))
    };
    let peers: BTreeSet<String> = moved[..shown]
        .iter()
        .filter_map(|(info, _)| peer_of(info))
        .collect();
    // Asked together: hosts that do not answer cost one deadline, not one each.
    let others: BTreeMap<String, Vec<SessionInfo>> =
        futures::future::join_all(peers.into_iter().map(|peer| async move {
            let theirs = sessions_of(&peer, paths).await;
            (peer, theirs)
        }))
        .await
        .into_iter()
        .collect();
    let mut text = String::new();
    for (info, _) in &moved[..shown] {
        let id = info.id.0.as_str();
        // A host that does not answer leaves the command with the id.
        let there = peer_of(info).map_or_else(
            || id.to_owned(),
            |peer| called_in(id, others.get(&peer).map_or(&[][..], Vec::as_slice)),
        );
        if let Some(note) = moved_note(info, &called_in(id, sessions), &there, pohunek) {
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
    paths: &Paths,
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
    let notes = moved_report(paths, listed, &every, &pohunek_of(host), false).await;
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
    paths: &Paths,
    info: &SessionInfo,
) -> Result<(), CliError> {
    if moved_note(info, "", "", "").is_none() {
        return Ok(());
    }
    let every = client.session_list(SessionListParams::default()).await?;
    let theirs = match info
        .custody
        .as_ref()
        .and_then(|custody| custody.peer.as_ref())
    {
        Some(peer) => sessions_of(&sanitize(&peer.label), paths).await,
        None => Vec::new(),
    };
    let here = called_in(&info.id.0, &every);
    let there = called_in(&info.id.0, &theirs);
    if let Some(note) = moved_note(info, &here, &there, "pohunek") {
        println!("{}", note.text());
    }
    Ok(())
}

/// `session list --moved`: what there is to say about every session another
/// host has a part in.
pub(crate) async fn run_list_moved(host: &str, paths: &Paths) -> Result<(), CliError> {
    let mut client = Client::connect_read(host, paths).await?;
    let sessions = client.session_list(SessionListParams::default()).await?;
    let notes = moved_report(paths, &sessions, &sessions, &pohunek_of(host), true).await;
    if notes.is_empty() {
        println!("No session has moved.");
    } else {
        print!("{notes}");
    }
    Ok(())
}
