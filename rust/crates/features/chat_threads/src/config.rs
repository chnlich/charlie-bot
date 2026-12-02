//! The `chat_threads:` config section: how external thread sessions archive.

use charliebot_core::config::{CharlieBotConfig, ConfigSection, SectionModel};
use charliebot_tasks::session_archive::ArchiveMode;
use serde::{Deserialize, Serialize};

/// The registered config section of the chat-threads feature.
pub const CONFIG_SECTION: &str = "chat_threads";

/// The `chat_threads:` config section. Unset, thread sessions archive by the server's TTL scanner.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatThreadsConfig {
  /// How a thread session archives: `ttl` lets the server close the idle session; `self` keeps the session's own
  /// close decision.
  #[serde(default = "default_archive_mode")]
  pub archive_mode: ArchiveMode,
}

impl Default for ChatThreadsConfig {
  fn default() -> Self {
    Self { archive_mode: default_archive_mode() }
  }
}

fn default_archive_mode() -> ArchiveMode {
  ArchiveMode::Ttl
}

impl SectionModel for ChatThreadsConfig {
  const KEY: &'static str = CONFIG_SECTION;
}

/// The registered `chat_threads:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<ChatThreadsConfig>(&[])
}

/// The configured thread archive mode.
pub fn configured_mode(config: &CharlieBotConfig) -> ArchiveMode {
  config.section::<ChatThreadsConfig>(CONFIG_SECTION).archive_mode
}
