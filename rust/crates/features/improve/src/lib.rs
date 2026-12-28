//! The improve loop: `charliebot improve start` runs an iterative worker loop on the task tree as one sequence.

#[macro_use(println)]
extern crate charliebot_core;

/// The improve loop's log target, which every `tracing` call of this crate names.
pub(crate) const LOG_TARGET: &str = "charliebot_improve";

pub mod api;
pub mod cli;
pub mod command;
pub mod controller;
pub mod crash_point;
mod dead_round;
mod entry;
mod expected_outputs;
mod foreign_runs;
pub mod judgment;
pub mod landing;
mod launch;
mod outside_stop;
pub mod reentry;
pub mod resume;
mod round;
pub mod sequence;
mod target_check;
pub mod user_stop;
pub(crate) mod wire;

#[cfg(test)]
mod recovery_tests;

pub use entry::register;
