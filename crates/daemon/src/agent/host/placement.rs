//! A runtime descriptor's `[placement]` table: how the runtime keeps a session
//! out of a shared host daemon.
//!
//! ```toml
//! requires = ["placement-v1"]
//!
//! [placement]
//! mode = "in_process"
//! keep_local_args = ["--no-daemon"]
//! ```
//!
//! A session's agent runs only inside processes its worker generation owns.
//! `mode = "in_process"` declares that the agent stays in the PTY's process
//! tree, in one of three ways:
//!
//! - `keep_local_args`: literal arguments, validated like `[runtime] args`,
//!   that the core adds to every create and resume launch. They are
//!   never part of the frozen resume snapshot, and a launch whose frozen
//!   arguments already hold all of them gets no second copy.
//! - `keep_local_handler = true`: the runtime's compiled integration handler
//!   contributes the launch input that keeps the agent local.
//! - neither: the agent has no daemon to keep out.
//!
//! `owned_helpers` declares helper processes the agent starts that leave the
//! PTY's POSIX session of their own (`requires = ["placement-owned-helper-v1"]`):
//! the worker's escape check leaves such a helper, and a process below it,
//! unreported while its parent chain still reaches the session.
//!
//! `mode = "owned_server"` is reserved for a backend this core does not
//! implement yet and is refused. A runtime that declares the table also gets
//! the worker's escape check.

// Rust guideline compliant 2026-11-06

use serde::Deserialize;

use super::definition::{validate_token, DefinitionError};
use super::naming::SESSION_NAME_PLACEHOLDER;

/// Maximum number of tokens in `[placement] keep_local_args`.
pub const MAX_KEEP_LOCAL_TOKENS: usize = 8;

/// Maximum number of entries in `[placement] owned_helpers`; the worker's
/// protocol bounds the same list.
pub(super) const MAX_OWNED_HELPERS: usize = pohunek_worker_protocol::MAX_PLACEMENT_OWNED_HELPERS;

/// Descriptor field the diagnostics of this module name.
const FIELD: &str = "placement.keep_local_args";

/// Descriptor field of the declared owned helpers.
const OWNED_HELPERS_FIELD: &str = "placement.owned_helpers";

/// The validated `[placement]` declaration of a runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    keep_local_args: Vec<String>,
    keep_local_handler: bool,
    owned_helpers: Vec<OwnedHelper>,
}

/// One helper process the runtime's agent starts.
///
/// A helper is identified by the exact file name of its executable and by the
/// exact argument the program receives as `argv[1]`. The worker matches both
/// against the running process — the file name of its `argv[0]` or its kernel
/// task name, and the element after it — so neither can be a pattern or a
/// prefix. A helper the runtime runs through an interpreter shows
/// `[interpreter, script, argument, ...]`, so its `argv[1]` is the script and
/// the declaration never matches it: declare the program that actually runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedHelper {
    executable: String,
    argv1: String,
}

impl OwnedHelper {
    /// Validates one declared helper.
    ///
    /// # Errors
    ///
    /// [`DefinitionError::Field`] naming `[placement] owned_helpers` for an
    /// executable that is not a plain file name of 1 to 64 bytes of `[A-Za-z0-9._-]`
    /// other than `.` and `..`, or a first argument that is empty, longer than
    /// 256 bytes, or holds a control character.
    fn new(executable: &str, argv1: &str) -> Result<Self, DefinitionError> {
        let plain_name = !executable.is_empty()
            && executable.len() <= pohunek_worker_protocol::MAX_OWNED_HELPER_EXECUTABLE_BYTES
            && executable != "."
            && executable != ".."
            && executable
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if !plain_name {
            return Err(DefinitionError::Field {
                field: OWNED_HELPERS_FIELD,
                reason: "executable must be a plain file name of 1..=64 bytes of [A-Za-z0-9._-]",
            });
        }
        if argv1.is_empty()
            || argv1.len() > pohunek_worker_protocol::MAX_OWNED_HELPER_ARGV1_BYTES
            || argv1.chars().any(char::is_control)
        {
            return Err(DefinitionError::Field {
                field: OWNED_HELPERS_FIELD,
                reason: "argv1 must be 1..=256 bytes without control characters",
            });
        }
        Ok(Self {
            executable: executable.to_owned(),
            argv1: argv1.to_owned(),
        })
    }

    /// The executable file name that identifies the helper.
    #[must_use]
    pub fn executable(&self) -> &str {
        &self.executable
    }

    /// The first argument that identifies the helper, its `argv[1]`.
    #[must_use]
    pub fn argv1(&self) -> &str {
        &self.argv1
    }
}

impl Placement {
    /// A placement that keeps the agent local by itself.
    #[must_use]
    pub fn nothing_to_add() -> Self {
        Self {
            keep_local_args: Vec::new(),
            keep_local_handler: false,
            owned_helpers: Vec::new(),
        }
    }

    /// A placement kept local by a literal argument list.
    ///
    /// # Errors
    ///
    /// [`DefinitionError::Field`] for no token or more than
    /// [`MAX_KEEP_LOCAL_TOKENS`], an empty, oversized or control-character
    /// token, or the `{session_name}` placeholder.
    pub fn with_args(tokens: Vec<String>) -> Result<Self, DefinitionError> {
        if tokens.is_empty() || tokens.len() > MAX_KEEP_LOCAL_TOKENS {
            return Err(DefinitionError::Field {
                field: FIELD,
                reason: "must hold 1..=8 tokens",
            });
        }
        for token in &tokens {
            validate_token(token, FIELD)?;
            if token.contains(SESSION_NAME_PLACEHOLDER) {
                return Err(DefinitionError::Field {
                    field: FIELD,
                    reason: "must not hold the {session_name} placeholder",
                });
            }
        }
        Ok(Self {
            keep_local_args: tokens,
            keep_local_handler: false,
            owned_helpers: Vec::new(),
        })
    }

    /// A placement kept local by the runtime's integration handler.
    #[must_use]
    pub fn with_handler() -> Self {
        Self {
            keep_local_args: Vec::new(),
            keep_local_handler: true,
            owned_helpers: Vec::new(),
        }
    }

    /// This placement declaring `owned_helpers` as the helper processes the
    /// agent owns; empty declares none.
    ///
    /// # Errors
    ///
    /// [`DefinitionError::Field`] naming `[placement] owned_helpers` for more
    /// than [`MAX_OWNED_HELPERS`] entries, a repeated entry, or an entry that
    /// [`OwnedHelper::new`] refuses.
    pub(super) fn with_owned_helpers(
        mut self,
        helpers: &[RawOwnedHelper],
    ) -> Result<Self, DefinitionError> {
        if helpers.is_empty() || helpers.len() > MAX_OWNED_HELPERS {
            return Err(DefinitionError::Field {
                field: OWNED_HELPERS_FIELD,
                reason: "must hold 1..=4 entries",
            });
        }
        let mut owned = Vec::with_capacity(helpers.len());
        for helper in helpers {
            let validated = OwnedHelper::new(&helper.executable, &helper.argv1)?;
            if owned.contains(&validated) {
                return Err(DefinitionError::Field {
                    field: OWNED_HELPERS_FIELD,
                    reason: "lists an entry twice",
                });
            }
            owned.push(validated);
        }
        self.owned_helpers = owned;
        Ok(self)
    }

    /// The literal arguments, empty when the placement declares none.
    #[must_use]
    pub fn keep_local_args(&self) -> &[String] {
        &self.keep_local_args
    }

    /// Whether the integration handler keeps the agent local.
    #[must_use]
    pub fn keeps_local_by_handler(&self) -> bool {
        self.keep_local_handler
    }

    /// The helper processes the agent owns, empty when it declares none.
    #[must_use]
    pub fn owned_helpers(&self) -> &[OwnedHelper] {
        &self.owned_helpers
    }

    /// The arguments to add to a launch whose frozen arguments are
    /// `frozen_args`: the declared ones, or none when the frozen arguments
    /// already hold all of them.
    #[must_use]
    pub fn launch_args(&self, frozen_args: &[String]) -> Vec<String> {
        if self
            .keep_local_args
            .iter()
            .all(|token| frozen_args.contains(token))
        {
            Vec::new()
        } else {
            self.keep_local_args.clone()
        }
    }
}

/// How the runtime stays out of a shared host daemon.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RawPlacementMode {
    /// The agent stays in the PTY's process tree.
    InProcess,
    /// A server the worker owns; not implemented yet.
    OwnedServer,
}

/// The raw `[placement]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPlacement {
    mode: RawPlacementMode,
    #[serde(default)]
    keep_local_args: Option<Vec<String>>,
    #[serde(default)]
    keep_local_handler: bool,
    #[serde(default)]
    owned_helpers: Option<Vec<RawOwnedHelper>>,
}

/// One declared helper of a raw `[placement]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawOwnedHelper {
    executable: String,
    argv1: String,
}

impl RawPlacement {
    /// Validates the table.
    ///
    /// # Errors
    ///
    /// [`DefinitionError::PlacementModeUnsupported`] for `owned_server`,
    /// [`DefinitionError::Field`] when both keep-local forms are declared, and
    /// the errors of [`Placement::with_args`] and
    /// [`Placement::with_owned_helpers`].
    pub(super) fn validated(&self) -> Result<Placement, DefinitionError> {
        match self.mode {
            RawPlacementMode::OwnedServer => Err(DefinitionError::PlacementModeUnsupported),
            RawPlacementMode::InProcess => {
                let placement = match (&self.keep_local_args, self.keep_local_handler) {
                    (Some(_), true) => {
                        return Err(DefinitionError::Field {
                            field: "placement",
                            reason: "keep_local_args and keep_local_handler are mutually exclusive",
                        })
                    }
                    (Some(tokens), false) => Placement::with_args(tokens.clone())?,
                    (None, true) => Placement::with_handler(),
                    (None, false) => Placement::nothing_to_add(),
                };
                match &self.owned_helpers {
                    Some(helpers) => placement.with_owned_helpers(helpers),
                    None => Ok(placement),
                }
            }
        }
    }
}
