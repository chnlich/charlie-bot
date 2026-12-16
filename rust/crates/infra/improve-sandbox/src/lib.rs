//! The writable paths of one improve round's sandbox allow-list.
//!
//! `direction_paths` returns the paths that one direction may write and the paths that every direction shares.
//! `tmp_directories` names the two `/tmp` directories that the round creates for one direction.
//! `round_cgroup` checks the round's cgroup, the one directory outside those lists that the boundary also allows.

mod paths;
mod round_cgroup;

pub use paths::{direction_paths, tmp_directories};
pub use round_cgroup::round_cgroup;
