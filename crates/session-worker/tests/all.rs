//! The integration tests of `pohunek-session-worker` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "output_path_cost.rs"]
mod output_path_cost;
#[path = "output_snapshot.rs"]
mod output_snapshot;
#[path = "program_status_probe.rs"]
mod program_status_probe;
#[path = "protocol_info.rs"]
mod protocol_info;
#[path = "pty_launch.rs"]
mod pty_launch;
#[path = "resources.rs"]
mod resources;
#[path = "terminal_queries.rs"]
mod terminal_queries;
#[path = "version.rs"]
mod version;
