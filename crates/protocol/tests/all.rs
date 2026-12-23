//! The integration tests of `pohunek-protocol` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "assistant_listing.rs"]
mod assistant_listing;
#[path = "claim_ownership.rs"]
mod claim_ownership;
#[path = "detection_explain.rs"]
mod detection_explain;
#[path = "fetch_ref_params.rs"]
mod fetch_ref_params;
#[path = "field_policy.rs"]
mod field_policy;
#[path = "host_capabilities.rs"]
mod host_capabilities;
#[path = "host_record_previous.rs"]
mod host_record_previous;
#[path = "package_setup_wire.rs"]
mod package_setup_wire;
#[path = "roundtrip.rs"]
mod roundtrip;
#[path = "runtime_exit_previous.rs"]
mod runtime_exit_previous;
#[path = "task_errors.rs"]
mod task_errors;
