//! The integration tests of `pohunek-test-support` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#![expect(
    clippy::duplicate_mod,
    reason = "each test module declares the support modules it uses with its own cfg and \
              lint attributes, so a test file compiles the same code here as on its own"
)]

#[path = "manifest_dir.rs"]
mod manifest_dir;
#[path = "reaper_root_isolation.rs"]
mod reaper_root_isolation;
#[path = "reaper_root_refusals.rs"]
mod reaper_root_refusals;
