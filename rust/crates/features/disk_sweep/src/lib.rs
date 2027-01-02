//! The task-worktree and standing-class cleanup feature.

mod archive;
pub mod config;
mod entry;
mod freed;
mod git;
mod mention_index;
mod process;
mod realpath_memo;
mod references;
mod sign;
pub mod standing;
pub mod sweep;

pub use entry::register;
pub use process::{UnreadableProcesses, withheld_lines};
