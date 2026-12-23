//! SDK client primitives for pohunek.

#![forbid(unsafe_code)]

mod budgets;
mod discovery;
mod error;
mod export_calls;
mod integration;
mod local_socket;
mod move_calls;
mod move_part;
mod notifications;
mod overlay_config;
mod paging;
mod recover;
mod resolution_notes;
mod session_new_gate;
mod ssh;
mod transport;

pub use budgets::{
    LIFECYCLE_STEP_BOUND_MS, RESUME_SWEEP_PASSES, SESSION_MOVE_REQUEST_BUDGET_MS,
    SESSION_NEW_REQUEST_BUDGET_MS, SESSION_REMOVE_REQUEST_BUDGET_MS,
    SESSION_REMOVE_TREE_REQUEST_BUDGET_MS, SESSION_RESUME_REQUEST_BUDGET_MS,
    SESSION_STOP_REQUEST_BUDGET_MS, SESSION_TAKE_BACK_REQUEST_BUDGET_MS,
    SESSION_TAKE_OVER_REQUEST_BUDGET_MS, WORKTREE_HOOK_TIMEOUT_MS,
};
#[doc(inline)]
pub use discovery::{
    discover_hosts, discover_hosts_report, discover_hosts_with_options, DiscoveryFailure,
    DiscoveryOptions, DiscoveryReport, DEFAULT_DISCOVERY_DEADLINE, DEFAULT_PROBE_CONCURRENCY,
    DEFAULT_PROBE_TIMEOUT, DISCOVERY_CACHE_TTL, DISCOVERY_LOCK_WAIT_MARGIN, MAX_DISCOVERY_DEADLINE,
};
pub use error::ClientError;
pub use export_calls::SANDBOX_TAKE_REQUEST_BUDGET_MS;
pub use local_socket::{local_socket_path, local_socket_path_for};
/// One provider snapshot a caller shares across resolutions of one invocation.
pub use netbird::{MonotonicClock, SharedStatus};
pub use overlay::{
    ConfiguredTransport, ExternalIdentity, ExternalIdentityKind, HostTarget, LocalIdentity,
    OverlayDiagnostic, OverlayRegistry, RegistryError,
};
pub use overlay_config::{
    default_overlay_registry, default_read_connect_timeout, default_read_deadline,
    diagnose_overlays, overlay_registry_from, OverlayConfig, DEFAULT_CONNECTING_STALE,
    DEFAULT_READ_CONNECT_TIMEOUT_MS, DEFAULT_READ_DEADLINE_MS, DEFAULT_REMOTE_PORT,
    MAX_CONNECTING_STALE_SECS, MAX_READ_CONNECT_TIMEOUT_MS, MAX_READ_DEADLINE_MS,
    MIN_CONNECTING_STALE_SECS, MIN_READ_CONNECT_TIMEOUT_MS, MIN_READ_DEADLINE_MS,
    OVERLAY_CONFIG_FILE, REMOTE_PORT_ENV,
};
pub use pohunek_platform::paths::{PathEnv, PathError, Platform, UnsafeEndpointReason};
pub use protocol;
pub use recover::{
    MemberOutcome, MemberRecovery, RECOVERY_NOTE_POLL_INTERVAL_MS, RECOVERY_NOTE_SETTLE_BUDGET_MS,
    SESSION_LOSS_GROUPS_REQUEST_BUDGET_MS, SESSION_RUNTIME_NOT_RECOVERABLE_CODE,
};
pub use resolution_notes::collect_resolution_notes;
pub use ssh::{
    HostConfig, HostEntry, HostTransport, SshHost, SshStream, ADMITTED_OPTION_KEYS,
    HOST_CONFIG_FILE, SSH_PROGRAM,
};
pub use transport::{
    attach_raw, attach_raw_local, attach_raw_local_with_options, attach_raw_ssh,
    attach_raw_ssh_with_options, attach_raw_tcp_addr, attach_raw_tcp_addr_with_options,
    attach_raw_with_options, connect_raw, connect_raw_local, connect_raw_local_with_options,
    connect_raw_ssh, connect_raw_ssh_with_options, connect_raw_tcp_addr,
    connect_raw_tcp_addr_with_options, connect_raw_with_options, is_local_host, names_this_machine,
    names_this_machine_in, next_request_id, pinned_host_id, remote_host_with_port,
    resolve_host_peer_in, resolve_host_target, resolve_host_target_in,
    session_new_request_deadline, Client, ClientOptions, OriginSource, RawStream, ResolvedHost,
    ResolvedPeer, SubscribeOptions, Subscription, DEFAULT_READ_CONNECT_TIMEOUT,
    DEFAULT_READ_DEADLINE, DEFAULT_REQUEST_TIMEOUT, LOCAL_HOST,
    SESSION_SEARCH_RESPONSE_HEADROOM_MS,
};
