//! Response budgets of the lifecycle requests: how long a client waits for work
//! the daemon bounds by its own limits.
//!
//! A shared fixture ties them to the TypeScript SDK.

// Rust guideline compliant 2026-12-23

/// A creation waits for bounded worker startup, the project's create hooks
/// and, with initial input, the host's configured reader grace. In a native
/// service, worker connection, initialization, and reader grace can each reach
/// 10 minutes. The pre-create and post-create hooks each run a host layer and
/// a repository layer capped at 5 minutes, 20 minutes in all. The remaining
/// 10 minutes cover the rest of creation, so this client bound does not race
/// those valid settings. A creation that asks for an input acknowledgement
/// (`input_ack_timeout_ms`) adds that window and the delivery bound
/// ([`protocol::MAX_SESSION_WAIT_MS`]) on top.
pub const SESSION_NEW_REQUEST_BUDGET_MS: u32 = 60 * 60 * 1_000;
/// Longest valid daemon bound of one lifecycle step, in milliseconds.
///
/// Worker connection, worker initialization, a job's exit timeout, and the
/// marker sweep's grace are each validated up to 10 minutes. A daemon test
/// ties this value to the daemon's validation maximum.
pub const LIFECYCLE_STEP_BOUND_MS: u32 = 10 * 60 * 1_000;
/// Signalling passes the daemon's marker sweep makes at most. A daemon test
/// ties this value to the sweep's pass limit.
pub const RESUME_SWEEP_PASSES: u32 = 3;
/// Lifecycle steps of a resume whose daemon bound is [`LIFECYCLE_STEP_BOUND_MS`]:
/// retiring the lost generation's job (1), the cleanup sweep (each signalling
/// pass waits a `SIGTERM` grace and a `SIGKILL` grace, plus one settle window),
/// the new worker's connection and initialization (2), and the rest of the
/// resume, such as the supervisor calls, the version probe and the native
/// store check (1).
const SESSION_RESUME_STEPS: u32 = 1 + (2 * RESUME_SWEEP_PASSES + 1) + 2 + 1;
/// A resume of a lost runtime waits for the previous generation's retirement,
/// a fresh marker sweep, and bounded worker startup, so its response budget
/// covers every step at its longest valid daemon bound rather than the
/// ordinary request timeout.
pub const SESSION_RESUME_REQUEST_BUDGET_MS: u32 = SESSION_RESUME_STEPS * LIFECYCLE_STEP_BOUND_MS;
/// Lifecycle steps of a stop (and of the stop a remove performs): the worker's stop, or the retirement
/// of a conflicted runtime's job (1), the cleanup sweep of a conflicted
/// runtime (each signalling pass waits a `SIGTERM` grace and a `SIGKILL`
/// grace, plus one settle window), and the rest of the call (1). A stop
/// queued behind a resume of the same session waits for that
/// operation's lifecycle lock as well; an elapsed budget then reports an
/// unknown outcome.
const SESSION_STOP_STEPS: u32 = 1 + (2 * RESUME_SWEEP_PASSES + 1) + 1;
/// A stop waits for the worker's bounded stop and, for a conflicted runtime,
/// the job's retirement and the cleanup sweep.
pub const SESSION_STOP_REQUEST_BUDGET_MS: u32 = SESSION_STOP_STEPS * LIFECYCLE_STEP_BOUND_MS;
/// Longest one worktree hook layer runs, in milliseconds. A daemon test ties
/// this value to the hook timeout the daemon enforces.
pub const WORKTREE_HOOK_TIMEOUT_MS: u32 = 5 * 60 * 1_000;
/// Hook runs a removal can wait for: the `pre-remove` and `post-remove` events,
/// each with a host layer and a repository layer.
const SESSION_REMOVE_HOOK_RUNS: u32 = 2 * 2;
/// A remove adds its worktree hooks to the stop it performs first, so its
/// budget is the stop budget plus every hook run at its timeout.
pub const SESSION_REMOVE_REQUEST_BUDGET_MS: u32 =
    SESSION_STOP_REQUEST_BUDGET_MS + SESSION_REMOVE_HOOK_RUNS * WORKTREE_HOOK_TIMEOUT_MS;
/// Taking over imports what was sent ahead and starts the agent, so it is
/// given as long as creating a session is.
pub const SESSION_TAKE_OVER_REQUEST_BUDGET_MS: u32 = SESSION_NEW_REQUEST_BUDGET_MS;
/// One `session.remove_tree` call removes up to
/// [`protocol::MAX_SESSION_REMOVE_TREE_SESSIONS`] sessions, each through the
/// normal removal safety, so its budget is the per-remove budget times the
/// cap.
#[allow(clippy::cast_possible_truncation, reason = "the tree cap fits u32")]
pub const SESSION_REMOVE_TREE_REQUEST_BUDGET_MS: u32 =
    protocol::MAX_SESSION_REMOVE_TREE_SESSIONS as u32 * SESSION_REMOVE_REQUEST_BUDGET_MS;
/// A move is answered once the target was asked what stands in its way, and each
/// step the daemon waits for there is bounded by a move's own limits, so it is
/// given as long as creating a session is.
pub const SESSION_MOVE_REQUEST_BUDGET_MS: u32 = SESSION_NEW_REQUEST_BUDGET_MS;
/// Taking a session back waits for its lifecycle lock, like a stop, and then
/// puts the archived conversation back.
pub const SESSION_TAKE_BACK_REQUEST_BUDGET_MS: u32 = SESSION_STOP_REQUEST_BUDGET_MS;
