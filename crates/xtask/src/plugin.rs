//! Plugin release tooling: `plugin build`, `plugin prove`, `plugin
//! features-check`, `plugin sync-lock` and `plugin lock-check`.
//!
//! `build` turns a package directory into the canonical archive a plugin
//! release attests; `prove` installs an archive through the index path on an
//! isolated daemon and reports a verdict as evidence; `features-check` refuses
//! a removed runtime feature a package still requires; `sync-lock` and
//! `lock-check` maintain the official plugin snapshot a release bundles. No
//! command reads a key file or a credential, and `prove` never launches the
//! runtime program of the package.

// Rust guideline compliant 2026-11-16

mod build;
mod features_check;
mod lock;
mod prove;

pub(crate) use build::{build, BuildArgs};
pub(crate) use features_check::{features_check, FeaturesCheckArgs};
pub(crate) use lock::{check, sync, LockCheckArgs, SyncLockArgs};
pub(crate) use prove::{prove, ProveArgs, Verdict};

/// The official index, schema 2, fetched when no `--index` names a document.
/// Public, no token. Same value as `OFFICIAL_INDEX_URL_V2` in
/// `crates/cli/src/commands/plugin_index.rs`, kept in sync by hand because
/// `xtask` must not depend on the CLI crate.
const OFFICIAL_INDEX_URL: &str =
    "https://github.com/pohunekd/pohunek-plugin-index/releases/latest/download/official-index-v2.json";
