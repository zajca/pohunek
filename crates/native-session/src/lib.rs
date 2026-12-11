//! Native session references and recovery.
//!
//! This crate owns the vocabulary every native-session resume shares: the
//! validated [`SessionRef`] value, the shell-free [`NativeSessionLaunch`]
//! template, and the [`NativeReferenceProvenance`] strategies (reported,
//! assigned, and the declared existence checks) by which core obtains and
//! verifies the reference a runtime resumes with. It never depends on the
//! daemon: the daemon re-exports these types at their historical `agent`
//! module paths, so persisted resume bindings keep one implementation.

// Rust guideline compliant 2026-10-12

#![deny(unsafe_code)]

pub mod native_launch;
pub mod native_reference;
pub mod session_ref;

#[doc(inline)]
pub use native_launch::{
    NativeArg, NativeArgs, NativeLaunchError, NativeSessionLaunch, REFERENCE_PLACEHOLDER,
};
#[doc(inline)]
pub use native_reference::{
    env_name_problem, generate_assigned_reference, is_plain_relative_path, AssignedPrefix,
    AssignedReference, DirNameExistence, ExistenceCheckKind, ExistenceDecl, ExistenceError,
    ExistenceSpec, FileExistence, LaunchView, NameMatch, NativeReferenceError,
    NativeReferenceProvenance, NativeReferenceStrategy, ReferenceCheckFailure, ReferenceExistence,
    RefusalPhase, RelocatingSetting, SettingsBase, StoreRoot, MAX_ASSIGNED_PREFIX_BYTES,
    MAX_EXISTENCE_DEPTH, MAX_EXISTENCE_ENTRIES, MAX_EXISTENCE_PATH_COMPONENTS,
    MAX_EXISTENCE_TEXT_BYTES, MAX_RELOCATING_ENTRIES,
};
#[doc(inline)]
pub use session_ref::{SessionRef, SessionRefKind};
