//! The integration tests of `pohunek-terminal` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#[path = "compositor.rs"]
mod compositor;
#[path = "degraded_snapshot.rs"]
mod degraded_snapshot;
#[path = "links.rs"]
mod links;
#[path = "links_read_failure.rs"]
mod links_read_failure;
#[path = "menu.rs"]
mod menu;
#[path = "screen_backend.rs"]
mod screen_backend;
