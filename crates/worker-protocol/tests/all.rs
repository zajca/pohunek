//! The integration tests of `pohunek-worker-protocol` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "control_compat.rs"]
mod control_compat;
#[path = "framing.rs"]
mod framing;
#[path = "version_response.rs"]
mod version_response;
#[path = "wire_spelling.rs"]
mod wire_spelling;
