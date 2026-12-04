//! The task-worktree, scratch-directory and standing-class cleanup feature.

mod archive;
pub mod config;
mod entry;
mod git;
mod linked;
mod process;
mod references;
pub mod standing;
pub mod sweep;

pub use entry::register;
