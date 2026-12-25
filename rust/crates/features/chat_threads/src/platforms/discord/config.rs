//! The `discord:` config section: the account map of the summon entrypoint. The `discord` section of
//! `credentials.yaml` has the same name, and its readers are here too.

use std::sync::Arc;

use charliebot_core::config::{
  ConfigError, ConfigSection, SectionError, SectionValue, parse_section_value,
};
use charliebot_core::credentials::{BOT_TOKEN_FIELD, CredentialValue, Credentials};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// The name of the `discord:` config section, and of the `discord` section of `credentials.yaml`.
pub(crate) const NAME: &str = charliebot_core::event_types::DISCORD_PLATFORM_KEY;

/// The `discord:` section. `allowed_users` maps a Discord user id to the person that account belongs to.
/// The first entry is the operator a session's direct message goes to. An empty map admits nobody.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
  #[serde(default)]
  pub allowed_users: IndexMap<String, String>,
}

pub fn section() -> ConfigSection {
  ConfigSection { key: NAME, legacy_keys: &[], parse: parse_section, dump: dump_section }
}

/// The bot token in the `discord` section of `credentials.yaml`, or `None` when the file leaves it unset.
pub(crate) fn bot_token(credentials: &Credentials) -> Option<&CredentialValue> {
  credentials.get(NAME, BOT_TOKEN_FIELD)
}

/// The bot token in the `discord` section of `credentials.yaml`, which must be set.
pub(crate) fn require_bot_token(credentials: &Credentials) -> Result<String, ConfigError> {
  credentials.require(NAME, BOT_TOKEN_FIELD)
}

/// The section's value as its model dumps it, which `charliebot config get discord` prints.
fn dump_section(value: &SectionValue) -> Result<serde_json::Value, String> {
  let settings =
    value.downcast_ref::<DiscordConfig>().ok_or("the discord section holds an unexpected value")?;
  serde_json::to_value(settings).map_err(|error| error.to_string())
}

/// The parsed section. A retired `allowed_user_ids` list fails with the message that names its successor.
fn parse_section(raw: &serde_yaml::Value) -> Result<SectionValue, SectionError> {
  if raw.as_mapping().is_some_and(|mapping| mapping.contains_key("allowed_user_ids")) {
    return Err(
      "discord.allowed_user_ids is retired: move each allowed Discord user id into discord.allowed_users \
                as <user id>: <the person that account belongs to>"
        .to_string()
        .into(),
    );
  }
  let settings: DiscordConfig = parse_section_value(raw.clone())?;
  Ok(Arc::new(settings))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_allowed_users_keep_the_order_the_file_lists_them_in() {
    let raw = serde_yaml::from_str("allowed_users:\n  \"9\": operator\n  \"1\": colleague\n")
      .expect("the fixture is YAML");
    let value = parse_section(&raw).expect("the section parses");
    let config = value.downcast_ref::<DiscordConfig>().expect("the Discord section");
    assert_eq!(config.allowed_users.keys().collect::<Vec<_>>(), ["9", "1"]);
  }
}
