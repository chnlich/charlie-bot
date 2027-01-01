//! The Slack platform: the Socket Mode summon listener, thread reply routes, driver, session fields, and turn hooks.

mod answer_check;
mod api;
pub mod auto_reply;
pub mod cli;
mod colleague;
pub(crate) mod config;
mod dm_label;
mod dm_post_guard;
mod download;
mod draft;
mod draft_answers;
mod draft_display;
mod draft_recipients;
mod draft_target;
pub mod driver;
pub(crate) mod entry;
mod event_types;
mod job_notices;
mod listen_hint;
mod listener_intake;
mod listener_platform;
mod mcp_markdown;
mod mcp_send;
pub mod metadata;
pub(crate) mod pictures;
mod post_mention;
mod posted_form;
mod reply_line;
mod slack_client;
pub mod slack_listener;
mod thread_adapter;
pub mod thread_contract;
pub mod token;
mod wait_answer;

pub use entry::register;

#[cfg(test)]
mod asked_tests;
#[cfg(test)]
mod elone_intake_tests;
#[cfg(test)]
mod follow_reply_tests;
#[cfg(test)]
mod link_audience_tests;
#[cfg(test)]
mod listener_acceptance_tests;
#[cfg(test)]
mod multi_listener_tests;
#[cfg(test)]
mod operator_dm_tests;
#[cfg(test)]
mod picture_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod ttl_archive_tests;
