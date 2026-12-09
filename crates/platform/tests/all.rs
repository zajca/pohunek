//! The integration tests of `pohunek-platform` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

// No `clippy::duplicate_mod` expectation here: the only shared support module is
// `support/mod.rs`, and exactly one of `launchd.rs` and `systemd.rs` declares it
// per platform, so it is never included twice in one build.

#[path = "control_group_scope.rs"]
mod control_group_scope;
#[path = "executable_trust_reasons.rs"]
mod executable_trust_reasons;
#[path = "executable_trust_root.rs"]
mod executable_trust_root;
#[path = "launchd.rs"]
mod launchd;
#[path = "logging_rotation.rs"]
mod logging_rotation;
#[path = "paths_contract.rs"]
mod paths_contract;
#[path = "process_lineage.rs"]
mod process_lineage;
#[path = "process_placement.rs"]
mod process_placement;
#[path = "systemd.rs"]
mod systemd;
