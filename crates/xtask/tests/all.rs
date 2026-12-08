//! The integration tests of `xtask` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "affected_ci.rs"]
mod affected_ci;
#[path = "checkout_root.rs"]
mod checkout_root;
#[path = "claude_canary.rs"]
mod claude_canary;
#[path = "claude_canary_capture.rs"]
mod claude_canary_capture;
#[path = "dependency_policy.rs"]
mod dependency_policy;
#[path = "detached_spawn_ratchet.rs"]
mod detached_spawn_ratchet;
#[path = "doc_drift.rs"]
mod doc_drift;
#[path = "docs_build.rs"]
mod docs_build;
#[path = "docs_validation.rs"]
mod docs_validation;
#[path = "exact_filter_guard.rs"]
mod exact_filter_guard;
#[path = "file_size_ratchet.rs"]
mod file_size_ratchet;
#[path = "hermetic_scan.rs"]
mod hermetic_scan;
#[path = "host_lock_guard.rs"]
mod host_lock_guard;
#[path = "knowledge_log.rs"]
mod knowledge_log;
#[path = "lifecycle_result_ratchet.rs"]
mod lifecycle_result_ratchet;
#[path = "no_special_dispatch.rs"]
mod no_special_dispatch;
#[path = "official_lock_shape.rs"]
mod official_lock_shape;
#[path = "package_affected.rs"]
mod package_affected;
#[path = "package_baseline.rs"]
mod package_baseline;
#[path = "package_build.rs"]
mod package_build;
#[path = "plugin_features_check.rs"]
mod plugin_features_check;
#[path = "plugin_index_ceremony.rs"]
mod plugin_index_ceremony;
#[path = "plugin_index_tooling.rs"]
mod plugin_index_tooling;
#[path = "plugin_lock.rs"]
mod plugin_lock;
#[path = "plugin_release.rs"]
mod plugin_release;
#[path = "production_deadline_ratchet.rs"]
mod production_deadline_ratchet;
#[path = "sdk_timing_ratchet.rs"]
mod sdk_timing_ratchet;
#[path = "test_artifact_lookup_guard.rs"]
mod test_artifact_lookup_guard;
#[path = "timing_deadline_ratchet.rs"]
mod timing_deadline_ratchet;
#[path = "timing_ratchet.rs"]
mod timing_ratchet;
