//! Delayed and watched triggers that admit scheduled task inputs.

pub mod end_record;
mod ended_move;
mod entry;
mod held_session;
pub mod pending_scan;
mod trigger_index;
mod trigger_list;
pub mod triggers;

pub use entry::register;
