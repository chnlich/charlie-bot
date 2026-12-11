//! The names of the services that the `charliebot_shutdown` line reports. A service registers under its name, and the
//! server reads each name's shutdown time back from the lifespan's records, so each name has one owner here.
//!
//! A service name is a concept of its own. A config section key or a platform name can spell the same word:
//! `charliebot_core::config::HOST_AUTH_SECTION_KEY` spells `host_auth`, and it is not this module's `HOST_AUTH`.

/// The Discord gateway service.
pub const DISCORD: &str = "discord";
/// The external usage poller.
pub const EXT_USAGE: &str = "ext_usage";
/// The Feishu long-connection service.
pub const FEISHU: &str = "feishu";
/// The host-auth poller.
pub const HOST_AUTH: &str = "host_auth";
/// The trace feature's merge pool.
pub const MERGE_POOL: &str = "merge_pool";
/// The cron scheduler.
pub const SCHEDULER: &str = "scheduler";
/// The Slack Socket Mode service.
pub const SLACK: &str = "slack";
