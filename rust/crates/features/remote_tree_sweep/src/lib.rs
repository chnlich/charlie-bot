//! The hourly remote-tree sweep: the scheduled handler `remote_tree_sweep` runs the remote runner's `--sweep` mode on the
//! build host's trees, and stops that run when it passes its time cap.

mod entry;
mod run;

pub use entry::register;
