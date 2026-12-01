//! Placement escape check: finds processes of a runtime generation that left
//! the PTY's POSIX session as a daemon.
//!
//! A session's agent must run only inside the generation's own process tree.
//! An agent that prewarms a shared host daemon puts it in a session of its own
//! (`setsid`), and that daemon then outlives the generation and serves others.
//! The check reports such a process. It signals nothing: the stop and the
//! removal sweep already end every marked process, and a wrong kill of an
//! owner's daemon would cost more than a missed report.
//!
//! A runtime may declare helper processes it owns ([`OwnedHelper`]): a helper
//! that is still a descendant of the PTY's session belongs to the generation,
//! and so does a process below it. The declaration never widens to a helper
//! whose parent chain left the session, and a match is only accepted while the
//! matched processes keep the identity the walk observed.

// Rust guideline compliant 2026-12-06

use std::collections::HashMap;

use pohunek_platform::process::{
    Error as PlatformError, Pid, ProcessFact, ProcessIdentity, ProcessInspector, ProcessSession,
};
use pohunek_worker_protocol::{EscapedProcess, PlacementOutcome, PlacementReport};

/// Most escaped processes one report names. The list is a diagnostic; a
/// generation with more shows the first ones by process id.
pub(crate) const MAX_REPORTED_PROCESSES: usize = 8;

/// Most parent links one helper walk follows before it gives up on the chain.
///
/// A helper of a real runtime sits a handful of links below the PTY child, so
/// the bound only stops a walk that cycles through a process table the host
/// reports inconsistently. Giving up leaves the process reported, which is the
/// fail-closed outcome.
const MAX_HELPER_CHAIN_HOPS: usize = 64;

/// A helper process the runtime's descriptor declares as owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnedHelper {
    executable: String,
    argv1: String,
}

impl OwnedHelper {
    /// The helper `declaration` names, or `None` when it is outside the wire
    /// bounds the protocol sets.
    pub(crate) fn from_declaration(
        declaration: &pohunek_worker_protocol::PlacementOwnedHelper,
    ) -> Option<Self> {
        declaration.within_bounds().then(|| Self {
            executable: declaration.executable.clone(),
            argv1: declaration.argv1.clone(),
        })
    }

    /// Whether `fact` runs this helper: it is the declared program — its kernel
    /// task name or the file name of its `argv[0]` — and the declared argument
    /// is the element after it, its `argv[1]`.
    ///
    /// Only a program the kernel started itself matches. A helper the runtime
    /// runs through an interpreter shows `[interpreter, script, argument, ...]`,
    /// as a shebang produces, so its `argv[1]` is the script and the declaration
    /// does not match it.
    ///
    /// A process whose argument vector the host withholds matches nothing, so
    /// it stays a finding rather than being excused.
    fn matches(&self, fact: &ProcessFact) -> bool {
        if fact.cmdline.get(1).map(String::as_str) != Some(self.argv1.as_str()) {
            return false;
        }
        fact.comm == self.executable
            || fact
                .cmdline
                .first()
                .is_some_and(|argument| file_name(argument) == Some(self.executable.as_str()))
    }
}

/// The file name `argument` ends with, or `None` for a value that names no
/// file.
fn file_name(argument: &str) -> Option<&str> {
    let name = argument.rsplit('/').next()?;
    (!name.is_empty()).then_some(name)
}

/// What the check needs to know about an armed runtime generation.
#[derive(Debug, Clone)]
pub(crate) struct Armed {
    /// POSIX session of the PTY child, read right after the spawn. `None` when
    /// the host could not report it, which makes every check unobservable.
    pub(crate) pty_session: Option<ProcessSession>,
    /// The generation's `POHUNEK_WORKER_INSTANCE_ID` marker.
    pub(crate) worker_instance_id: String,
    /// Process id of the worker itself, which is never a finding.
    pub(crate) worker_pid: Pid,
    /// Helper processes the runtime's placement declares as its own; empty for
    /// a runtime that declares none.
    pub(crate) owned_helpers: Vec<OwnedHelper>,
}

/// Runs one check over the same-user process table.
///
/// A process is an escape when it is outside the PTY's POSIX session, carries
/// the generation's marker, and is named for the provider
/// (`named_for_provider`) or holds a listening socket, unless it belongs to a
/// declared helper ([`OwnedHelper`]) that still reaches the PTY's session. The
/// tests run from the cheapest to the dearest, so the socket tables are read
/// only for processes that already belong to the generation.
///
/// A process whose facts the host withholds cannot be attributed to the
/// generation and is skipped: another session's agent of the same provider
/// routinely hides its environment, and reporting every check unobservable for
/// it would hide the findings the check exists for. The report is unobservable
/// only when the host cannot answer the question at all, or when a process
/// that carries the marker cannot be classified.
pub(crate) fn survey(
    inspector: &dyn ProcessInspector,
    armed: &Armed,
    named_for_provider: &dyn Fn(Pid) -> bool,
) -> PlacementReport {
    let Some(pty_session) = armed.pty_session else {
        return unobservable();
    };
    let Ok(facts) = inspector.same_user_processes() else {
        return unobservable();
    };
    let table: HashMap<Pid, &ProcessFact> = facts.iter().map(|fact| (fact.pid, fact)).collect();
    let mut escaped = Vec::new();
    let mut unclassified = 0_usize;
    for fact in &facts {
        if fact.pid == armed.worker_pid {
            continue;
        }
        match inspector.process_session(fact.pid) {
            Ok(Some(session)) if session == pty_session => continue,
            Ok(Some(_)) => {}
            Err(PlatformError::Unavailable { .. }) => return unobservable(),
            Ok(None) | Err(_) => continue,
        }
        // The marker is a single small read, so it filters before the listener
        // test, which parses the socket tables.
        match inspector.ownership_markers(fact.pid) {
            Ok(markers)
                if markers.worker_instance_id.as_deref()
                    == Some(armed.worker_instance_id.as_str()) => {}
            Ok(_) | Err(_) => continue,
        }
        let named = named_for_provider(fact.pid);
        if !named {
            match inspector.holds_listener(fact.pid) {
                Ok(Some(true)) => {}
                Err(PlatformError::Unavailable { .. }) => return unobservable(),
                Ok(Some(false) | None) | Err(PlatformError::Race { .. }) => continue,
                Err(_) => {
                    unclassified += 1;
                    continue;
                }
            }
        }
        match owned_helper_verdict(inspector, armed, &table, pty_session, fact) {
            HelperVerdict::Owned => {}
            HelperVerdict::Escaped => escaped.push(EscapedProcess {
                pid: fact.pid,
                comm: fact.comm.clone(),
            }),
            HelperVerdict::Unavailable => return unobservable(),
        }
    }
    if !escaped.is_empty() {
        escaped.sort_by_key(|process| process.pid);
        escaped.truncate(MAX_REPORTED_PROCESSES);
        return PlacementReport {
            outcome: PlacementOutcome::Escaped,
            processes: escaped,
        };
    }
    if unclassified > 0 {
        return unobservable();
    }
    PlacementReport {
        outcome: PlacementOutcome::Clean,
        processes: Vec::new(),
    }
}

/// How a marked process outside the PTY's session is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperVerdict {
    /// A declared helper, or a process below one, that still reaches the
    /// session.
    Owned,
    /// Nothing declares it, or its chain left the session.
    Escaped,
    /// The host withheld the parent chain, so the process cannot be judged.
    Unavailable,
}

/// Judges `candidate` against the declared helpers.
///
/// The walk follows the process table snapshot upwards from the candidate. The
/// candidate belongs to the generation when the chain holds a declared helper
/// (the candidate itself included) and reaches the PTY's POSIX session, and
/// every process the chain rested on still holds the start identity the
/// snapshot recorded: a parent link read before a process id was reused proves
/// nothing. The anchor in the session is therefore a snapshot process too, so a
/// process the host hides can never excuse the candidate.
fn owned_helper_verdict(
    inspector: &dyn ProcessInspector,
    armed: &Armed,
    table: &HashMap<Pid, &ProcessFact>,
    pty_session: ProcessSession,
    candidate: &ProcessFact,
) -> HelperVerdict {
    if armed.owned_helpers.is_empty() {
        return HelperVerdict::Escaped;
    }
    let mut helper: Option<ProcessIdentity> = helper_of(&armed.owned_helpers, table, candidate.pid);
    let mut anchor: Option<ProcessIdentity> = None;
    let mut current = candidate.pid;
    for _ in 0..MAX_HELPER_CHAIN_HOPS {
        let Some(parent) = parent_of(table, current) else {
            break;
        };
        if parent == current {
            break;
        }
        let Some(parent_fact) = table.get(&parent) else {
            break;
        };
        match inspector.process_session(parent) {
            Ok(Some(session)) if session == pty_session => {
                anchor = Some(parent_fact.identity());
                break;
            }
            Ok(_) => {}
            Err(PlatformError::Unavailable { .. }) => return HelperVerdict::Unavailable,
            Err(_) => break,
        }
        if helper.is_none() {
            helper = helper_of(&armed.owned_helpers, table, parent);
        }
        current = parent;
    }
    let (Some(anchor), Some(helper)) = (anchor, helper) else {
        return HelperVerdict::Escaped;
    };
    let mut observed = vec![candidate.identity(), helper, anchor];
    observed.sort_by_key(|identity| identity.pid);
    observed.dedup();
    for identity in observed {
        match inspector.identity(identity.pid) {
            Ok(Some(current)) if current == identity => {}
            Err(PlatformError::Unavailable { .. }) => return HelperVerdict::Unavailable,
            Ok(_) | Err(_) => return HelperVerdict::Escaped,
        }
    }
    HelperVerdict::Owned
}

/// The parent of `pid` within the process table snapshot, or `None` when the
/// snapshot does not hold it.
fn parent_of(table: &HashMap<Pid, &ProcessFact>, pid: Pid) -> Option<Pid> {
    table.get(&pid).map(|fact| fact.ppid)
}

/// The identity of `pid`, when the snapshot shows it running a declared
/// helper.
fn helper_of(
    helpers: &[OwnedHelper],
    table: &HashMap<Pid, &ProcessFact>,
    pid: Pid,
) -> Option<ProcessIdentity> {
    let fact = table.get(&pid)?;
    helpers
        .iter()
        .any(|helper| helper.matches(fact))
        .then(|| fact.identity())
}

fn unobservable() -> PlacementReport {
    PlacementReport {
        outcome: PlacementOutcome::Unobservable,
        processes: Vec::new(),
    }
}
