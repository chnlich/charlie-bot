//! The chat platforms the shared thread engine serves: Slack (Socket Mode), Feishu (WebSocket frames) and Discord (the
//! gateway). Each module holds the platform's listener, client, commands and its wiring; the shared engine is the
//! parent crate's modules.

pub mod discord;
pub mod feishu;
pub mod slack;
