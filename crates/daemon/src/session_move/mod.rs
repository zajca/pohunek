//! Moving sessions between hosts: who is admitted.
//!
//! [`allow_list`] is the owner's `move.toml`; [`admission`] ties an overlay
//! connection to the peer that list pins.

// Rust guideline compliant 2026-06-26

pub mod admission;
pub mod allow_list;
pub mod repository;
#[cfg(test)]
mod stream_tests;
#[cfg(test)]
mod tests;
