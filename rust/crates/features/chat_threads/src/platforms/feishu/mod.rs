//! The Feishu package registers the long-connection service, internal routes, config section, session fields and turn
//! contribution for the Feishu thread entrypoint, and the `charliebot feishu` verbs.

mod adapter;
mod api;
mod api_base;
pub mod cli;
mod client;
mod commands;
pub(crate) mod config;
pub mod driver;
mod entry;
mod event;
mod event_types;
mod fields;
mod frame;
#[cfg(test)]
mod group_message_tests;
mod listener;
#[cfg(test)]
mod listener_acceptance_tests;
mod listener_intake;
mod listener_platform;
mod members;
mod mentions;
pub mod metadata;
mod operator_dm;
#[cfg(test)]
mod operator_dm_tests;
mod owners;
mod package;
mod read_view;
#[cfg(test)]
mod read_view_tests;
#[cfg(test)]
mod test_support;
pub mod thread_contract;
mod user_token;

pub use entry::register;
pub use user_token::HOSTS;
