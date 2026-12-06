//! The task-worktree and standing-class cleanup feature.

mod archive;
pub mod config;
mod entry;
mod freed;
mod git;
mod process;
mod references;
pub mod standing;
pub mod sweep;

pub use entry::register;
