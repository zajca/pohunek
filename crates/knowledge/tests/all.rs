//! The integration tests of `pohunek-knowledge` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "protocol_conversion.rs"]
mod protocol_conversion;

#[path = "published_bundle.rs"]
mod published_bundle;
