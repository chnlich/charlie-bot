//! The `charliebot` CLI's library: the command modules the dispatcher in `main.rs` routes to. The switch tests reach
//! `commands::switch_helper` through this target, so the group runs the same code as the release binary.

#[macro_use(print, println, eprint, eprintln)]
extern crate charliebot_core;

pub mod commands;
pub mod exit_note;
pub mod host;
pub mod launcher;
pub mod session_cgroup;
