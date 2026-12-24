//! The Discord platform: registers the gateway service, internal routes, config section, session fields and turn
//! contribution for the Discord thread entrypoint.

mod api;
mod api_base;
pub mod cli;
pub(crate) mod config;
pub mod discord_client;
mod discord_commands;
pub mod discord_listener;
pub mod driver;
mod entry;
mod event_types;
mod listener_intake;
mod listener_platform;
pub mod metadata;
pub(crate) mod operator_dm;
mod origin_keys;
mod post_lookup;
mod presence;
pub mod thread_contract;

pub use entry::register;

#[cfg(test)]
mod listener_acceptance_tests;
#[cfg(test)]
mod operator_dm_tests;
#[cfg(test)]
pub(crate) mod test_support;
