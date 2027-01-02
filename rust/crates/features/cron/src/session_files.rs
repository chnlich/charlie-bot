//! The session-file move: files that a session closed days ago keeps for itself go to an encrypted restic copy, are
//! compared byte for byte, and only then leave the local disk. A copy ends after its days, and one command brings
//! files back.
//!
//! No local file is removed without an equal comparison of that file against a finished dump of the snapshot in the
//! same run.

pub mod config;
mod entry;
mod free_space;
mod mover;
mod references;
mod restore;
mod select;
mod snapshots;
#[cfg(test)]
mod tests;

pub use entry::register;
pub use mover::{load_settings, plan_list};
pub use restore::restore;
pub use select::{Kept, KeptReason, Movable, Plan, PlannedSession};
