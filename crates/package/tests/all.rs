//! The integration tests of `pohunek-package` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#![expect(
    clippy::duplicate_mod,
    reason = "each test module declares the support modules it uses with its own cfg and \
              lint attributes, so a test file compiles the same code here as on its own"
)]

#[path = "archive.rs"]
mod archive;
#[path = "catalog.rs"]
mod catalog;
#[path = "catalog_state.rs"]
mod catalog_state;
#[path = "directory.rs"]
mod directory;
#[path = "index_state.rs"]
mod index_state;
#[path = "install.rs"]
mod install;
#[path = "plugin_index.rs"]
mod plugin_index;
#[path = "registry.rs"]
mod registry;
#[path = "revoked_digests.rs"]
mod revoked_digests;
