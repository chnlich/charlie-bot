//! A website in the Chrome window that the user's own computer shares with the agent. The browser extension
//! (`web/features/browser/extension`) opens a WebSocket to `/ws/browser`, `charliebot browser` sends commands through
//! `/api/browser/command`, and `/browser/connect` hands out the connection code and the extension.
//!
//! Everything lives in memory. The extension owns the list of open tabs and states it again on each connection, so a
//! server restart keeps them. Typed text, pictures and the connection code reach no log.

#[macro_use(println)]
extern crate charliebot_core;

pub mod cli;
mod code;
mod command;
mod entry;
mod hub;
mod socket;
mod ticket;
mod zip;

pub use entry::{PACKAGE, register};
