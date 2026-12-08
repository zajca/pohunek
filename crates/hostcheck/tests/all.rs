//! The integration tests of `pohunek-hostcheck` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "overlay_checks.rs"]
mod overlay_checks;
#[path = "worker_probe.rs"]
mod worker_probe;
