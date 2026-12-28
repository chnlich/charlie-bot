//! The labeled-entry memory store's server half. It reads and scaffolds the store, selects the
//! memory each run's instructions take, and exposes the store root to the diff view. The `memory` CLI lives in
//! this crate beside it.

#[macro_use(print, println, eprintln)]
extern crate charliebot_core;

pub mod cli;
mod commit_gate;
mod entry;
pub mod memory;
mod store_root;
mod turn_contribution;

pub use entry::{MemoryEntries, register, seed_at_boot};

#[cfg(test)]
mod tests;
