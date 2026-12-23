//! The integration tests of `pohunek-client` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "config_registry_reads.rs"]
mod config_registry_reads;
#[path = "diagnose_overlays.rs"]
mod diagnose_overlays;
#[path = "discovery_snapshot.rs"]
mod discovery_snapshot;
#[path = "export_deadline.rs"]
mod export_deadline;
#[path = "failed_overlays_remedy.rs"]
mod failed_overlays_remedy;
#[path = "lifecycle_budgets.rs"]
mod lifecycle_budgets;
#[path = "local_socket_path.rs"]
mod local_socket_path;
#[path = "netbird_cancellation.rs"]
mod netbird_cancellation;
#[path = "newer_daemon_results.rs"]
mod newer_daemon_results;
#[path = "own_name.rs"]
mod own_name;
#[path = "peer_state.rs"]
mod peer_state;
#[path = "project_list_old_daemon.rs"]
mod project_list_old_daemon;
#[path = "raw_stream.rs"]
mod raw_stream;
#[path = "read_deadline.rs"]
mod read_deadline;
#[path = "reconnect.rs"]
mod reconnect;
#[path = "recovery_note_settles.rs"]
mod recovery_note_settles;
#[path = "remove_tree_gates.rs"]
mod remove_tree_gates;
#[path = "request_response.rs"]
mod request_response;
#[path = "retention_selector_gates.rs"]
mod retention_selector_gates;
#[path = "search_gates.rs"]
mod search_gates;
#[path = "session_attention_isolation.rs"]
mod session_attention_isolation;
#[path = "session_list_old_daemon.rs"]
mod session_list_old_daemon;
#[path = "session_new_agent_options.rs"]
mod session_new_agent_options;
#[path = "session_new_fetch_ref.rs"]
mod session_new_fetch_ref;
#[path = "session_new_request_id.rs"]
mod session_new_request_id;
#[path = "session_new_sandbox.rs"]
mod session_new_sandbox;
#[path = "session_new_secret_env.rs"]
mod session_new_secret_env;
#[path = "session_new_skip_repo_hooks.rs"]
mod session_new_skip_repo_hooks;
#[path = "session_tree_gates.rs"]
mod session_tree_gates;
#[path = "ssh_host_policy.rs"]
mod ssh_host_policy;
#[path = "static_peers.rs"]
mod static_peers;
#[path = "subscription.rs"]
mod subscription;
#[path = "subscription_lag.rs"]
mod subscription_lag;
