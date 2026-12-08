//! The integration tests of `pohunek-overlay-tailscale` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "provider.rs"]
mod provider;
