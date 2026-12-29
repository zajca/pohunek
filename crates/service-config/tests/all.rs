//! The integration tests of `pohunek-service-config` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "attach_ownership.rs"]
mod attach_ownership;
#[path = "memory_tables.rs"]
mod memory_tables;
#[path = "sandbox_section.rs"]
mod sandbox_section;
#[path = "service_config.rs"]
mod service_config;
#[path = "support.rs"]
mod support;
