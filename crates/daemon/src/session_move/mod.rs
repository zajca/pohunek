//! Moving sessions between hosts: who is admitted.
//!
//! [`allow_list`] is the owner's `move.toml`; [`admission`] ties an overlay
//! connection to the peer that list pins.

// Rust guideline compliant 2026-06-26

pub mod admission;
pub mod allow_list;
pub(crate) mod drive;
pub(crate) mod peer;
pub(crate) mod prepare;
pub mod repository;
pub mod settle;
#[cfg(test)]
mod stream_tests;
pub(crate) mod take_over;
#[cfg(test)]
pub(crate) mod tests;
