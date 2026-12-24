//! Commands printed for a person to paste and for an agent to run.
//!
//! A command names the host it belongs to when that is not this machine, and
//! every argument is one shell word. Some commands are refused from another
//! host, so those say on which host to run them instead.

// Rust guideline compliant 2026-06-26

use std::borrow::Cow;
use std::fmt;

use super::plugin::sanitize;
use crate::target::is_local_host;

/// `word` as one argument of a POSIX shell.
pub(crate) fn quoted(word: &str) -> Cow<'_, str> {
    // Characters no shell reads as anything but themselves. `~` and `=` expand
    // only at the start of a word, which is checked apart.
    let plain = !word.is_empty()
        && !word.starts_with(['~', '='])
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:@+=,%~".contains(&byte));
    if plain {
        Cow::Borrowed(word)
    } else {
        Cow::Owned(format!("'{}'", word.replace('\'', "'\\''")))
    }
}

/// One command as it is typed, and where it has to be typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) command: String,
    /// The host the person has to be on; absent when the command works here.
    pub(crate) run_on: Option<String>,
}

impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(host) = &self.run_on {
            write!(f, "on {host}, run: ")?;
        }
        f.write_str(&self.command)
    }
}

impl From<String> for Line {
    fn from(command: String) -> Self {
        Self {
            command,
            run_on: None,
        }
    }
}

/// The host something belongs to, as seen from this terminal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Place(Option<String>);

impl Place {
    /// This machine.
    pub(crate) fn here() -> Self {
        Self(None)
    }

    /// The host `name`; `own` is this machine's name on the overlay, under
    /// which another host's records know it.
    pub(crate) fn new(name: &str, own: Option<&str>) -> Self {
        let local = is_local_host(name) || own.is_some_and(|own| own.eq_ignore_ascii_case(name));
        Self((!local).then(|| sanitize(name)))
    }

    /// The host's name, when it is not this machine.
    pub(crate) fn host(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// `pohunek <words>` about this host, run from this terminal.
    pub(crate) fn run(&self, words: &[&str]) -> Line {
        let mut command = String::from("pohunek");
        if let Some(host) = &self.0 {
            command.push_str(" --host ");
            command.push_str(&quoted(host));
        }
        push_words(&mut command, words);
        command.into()
    }

    /// `pohunek <words>` that this host takes only from itself.
    pub(crate) fn only_there(&self, words: &[&str]) -> Line {
        let mut command = String::from("pohunek");
        push_words(&mut command, words);
        Line {
            command,
            run_on: self.0.clone(),
        }
    }

    /// The command that opens the session `session` of this host.
    pub(crate) fn attach(&self, session: &str) -> Line {
        match &self.0 {
            None => self.run(&["attach", session]),
            // `<host>/<session>` is split at the first slash.
            Some(host) if host.contains('/') => self.run(&["attach", session]),
            Some(host) => Self::here().run(&["attach", &format!("{host}/{session}")]),
        }
    }
}

fn push_words(command: &mut String, words: &[&str]) {
    for word in words {
        command.push(' ');
        command.push_str(&quoted(word));
    }
}
