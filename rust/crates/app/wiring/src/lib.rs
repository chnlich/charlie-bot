//! The composition root both binaries share: every runtime, feature and backend registration in the server's order,
//! and the process objects those registrations serve.
//!
//! One crate owns the list, so the server binary and the CLI binary cannot drift: a feature added here reaches both.
//! `helper_entry` owns the argv entries a binary serves before it registers, the OpenCode relay included.

mod entry;
pub mod helper_entry;
mod objects;
mod ui_text_config;

pub use entry::{Wired, hooks, register_all, seed_default_cron_tasks, seed_memory_store};
pub use objects::{LateObjects, build_objects};
