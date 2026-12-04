//! `web/features/slack`: the Socket Mode summon listener, thread reply routes, service, session fields, and turn hooks.

mod api;
pub mod cli;
mod colleague;
mod config;
mod download;
mod draft;
mod draft_target;
mod entry;
mod event_types;
mod listener_intake;
mod listener_platform;
pub mod metadata;
mod service;
mod slack_client;
pub mod slack_listener;
mod thread_adapter;
pub mod thread_contract;
pub mod token;
mod turn_contribution;

pub use entry::register;

#[cfg(test)]
mod follow_reply_tests;
#[cfg(test)]
mod listener_acceptance_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod ttl_archive_tests;
