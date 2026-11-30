//! The foreground filter of the OSC 7501 program-status probe.
//!
//! A probe-waiting program (Claude Code, Pi) enables its status reports only
//! after the terminal echoes `ESC ] 7501 ; ? ESC \`. The replies themselves
//! are queued and written by the shared reply task of
//! [`crate::query::answer_replies`], in stream order with the basic-query
//! replies; this module only decides which programs the worker may answer.

// Rust guideline compliant 2026-06-26

use std::sync::Arc;

use tracing::{event, Level};

use pohunek_platform::process::{HostInspector, Pid, ProcessInspector, ProcessMatchers};
use pohunek_worker_protocol::ProcessPatterns;

/// Decides whether the program in the PTY foreground may be answered.
///
/// A session whose own runtime does not answer the probe (a shell) answers it
/// only for the programs the launch plan lists, judged by the same
/// [`ProcessMatchers`] the daemon uses to recognise them. The check runs when a
/// reply is about to be written, against the members of the terminal's
/// foreground process group at that moment.
#[derive(Debug)]
pub(crate) struct ForegroundProbeFilter {
    programs: Vec<ProcessMatchers>,
    /// The PTY's root process, known once the child is spawned.
    root_pid: Option<Pid>,
    inspector: Arc<HostInspector>,
}

impl ForegroundProbeFilter {
    /// Compiles the listed programs.
    ///
    /// # Errors
    ///
    /// Returns the diagnostic of the first pattern the regex engine rejects.
    pub(crate) fn new(programs: &[ProcessPatterns]) -> Result<Self, String> {
        let programs = programs
            .iter()
            .map(|entry| ProcessMatchers::from_patterns(&entry.comm, &entry.cmdline))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            programs,
            root_pid: None,
            inspector: Arc::new(HostInspector::new()),
        })
    }

    /// Binds the filter to the PTY whose root process is `root_pid`.
    pub(crate) fn bound_to(mut self, root_pid: Pid) -> Self {
        self.root_pid = Some(root_pid);
        self
    }

    /// Whether a process of the current foreground group matches a listed
    /// program. Any failure to read the group answers no.
    pub(crate) fn allows(&self) -> bool {
        let Some(root_pid) = self.root_pid else {
            return false;
        };
        let group = match self.inspector.foreground_process_group(root_pid) {
            Ok(Some(group)) => group,
            Ok(None) => return false,
            Err(error) => {
                event!(
                    name: "worker.probe.foreground.unreadable",
                    Level::DEBUG,
                    error.message = %error,
                    "foreground process group unreadable, probe not answered: {{error.message}}",
                );
                return false;
            }
        };
        // A shell without job control keeps a started program in the shell's own
        // process group, so every member of the foreground group counts.
        let mut members = match self.inspector.descendants(root_pid) {
            Ok(members) => members,
            Err(error) => {
                event!(
                    name: "worker.probe.foreground.unreadable",
                    Level::DEBUG,
                    error.message = %error,
                    "foreground processes unreadable, probe not answered: {{error.message}}",
                );
                return false;
            }
        };
        if let Ok(Some(root)) = self.inspector.process(root_pid) {
            members.push(root);
        }
        members
            .iter()
            .filter(|member| member.pgid == group)
            .any(|member| self.programs.iter().any(|program| program.matches(member)))
    }
}
