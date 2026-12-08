//! The integration tests of `pohunek-assistant` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "launch_request_id.rs"]
mod launch_request_id;
#[path = "launch_workdir.rs"]
mod launch_workdir;
#[path = "materialize_newer_daemon.rs"]
mod materialize_newer_daemon;
#[path = "prompt_contract.rs"]
mod prompt_contract;
#[path = "select_agent.rs"]
mod select_agent;
