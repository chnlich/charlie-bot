//! The `slack:` section: the operator allow-list for Slack summons. The `slack` section of `credentials.yaml` has the same
//! name, and its readers are here too.

use std::path::Path;

use charliebot_core::config::source::{config_path, read_config_document};
use charliebot_core::config::{CharlieBotConfig, ConfigError, ConfigSection, SectionModel};
use charliebot_core::credentials::{CredentialValue, Credentials, Unreadable};
use charliebot_core::reply_to::Place;
use serde::{Deserialize, Serialize};

const LEGACY_KEYS: &[(&str, &str)] = &[
  ("slack_allowed_user_ids", "slack.allowed_user_ids"),
  ("credentials: slack_bot_token", "slack.bot_token"),
  ("credentials: slack_app_token", "slack.app_token"),
  ("credentials: slack_user_token", "slack.user_token"),
];

/// The Slack user ids of the operators: a mention or thread message from a listed id may start or continue a session, and
/// the operator's presence in a channel or thread decides whether the bot replies there. Unknown keys fail the load, so a
/// retired key (`colleague_user_ids`) must leave the config before the server reads it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SlackConfig {
  /// Set this to the Slack user ids of the operators. A mention or thread message from a listed id may start or
  /// continue a session. A message from a user in neither list is ignored. While this list is empty, the Slack listener
  /// does not start. The first id is the host owner, and a failed backup sends that id a DM.
  #[serde(default)]
  pub allowed_user_ids: Vec<String>,
  /// The GitHub organizations whose public and internal repositories the auto-reply may read. Empty means no GitHub
  /// material reaches a reply.
  #[serde(default)]
  pub auto_reply_orgs: Vec<String>,
  /// The ssh aliases of the Slurm hosts the auto-reply may read a job's status and readable log from. Empty means no job
  /// material reaches a reply, and no ssh process starts. Each alias is a plain ssh host alias, with no user or port.
  #[serde(default)]
  pub auto_reply_job_hosts: Vec<String>,
  /// The places where an automatic reply is sent without a click. A place not listed keeps its reply as a draft for the
  /// operator. Empty means every reply stays a draft.
  #[serde(default = "default_auto_send_places")]
  pub auto_send_places: Vec<Place>,
}

impl Default for SlackConfig {
  fn default() -> Self {
    Self {
      allowed_user_ids: Vec::new(),
      auto_reply_orgs: Vec::new(),
      auto_reply_job_hosts: Vec::new(),
      auto_send_places: default_auto_send_places(),
    }
  }
}

fn default_auto_send_places() -> Vec<Place> {
  vec![Place::PublicChannel]
}

/// The profile's `slack:` section read from `<home>`, for a CLI process that loads no server config. An absent or
/// empty section is the default.
pub(crate) fn read_section(home: &Path) -> anyhow::Result<SlackConfig> {
  let raw = read_config_document(&config_path(home))?;
  Ok(match raw.get(NAME).filter(|section| !section.is_null()) {
    Some(section) => serde_json::from_value(serde_json::to_value(section)?)?,
    None => SlackConfig::default(),
  })
}

/// The places whose drafts the program may send by itself, read from the config as it is now.
pub fn auto_send_places(cfg: &CharlieBotConfig) -> Vec<Place> {
  cfg.section::<SlackConfig>(NAME).auto_send_places.clone()
}

/// The name of the registered `slack:` config section, and of the `slack` section of `credentials.yaml`.
pub(crate) const NAME: &str = charliebot_core::event_types::SLACK_PLATFORM_KEY;

/// The `slack` credential field of the app-level token, which Socket Mode connects with.
pub(crate) const APP_TOKEN_FIELD: &str = "app_token";

/// The `slack` credential field of the operator's user token. It reads a user's name when the bot token cannot.
pub(crate) const USER_TOKEN_FIELD: &str = "user_token";

/// The `slack` credential field `field`, `None` when `credentials.yaml` leaves it unset.
pub(crate) fn credential_value<'a>(
  credentials: &'a Credentials,
  field: &str,
) -> Result<Option<&'a CredentialValue>, Unreadable> {
  credentials.get(NAME, field)
}

/// The `slack` credential field `field`, which must be set.
pub(crate) fn require_credential(
  credentials: &Credentials,
  field: &str,
) -> Result<String, ConfigError> {
  credentials.require(NAME, field)
}

impl SectionModel for SlackConfig {
  const KEY: &'static str = NAME;
}

/// The registered `slack:` config section.
pub(crate) fn section() -> ConfigSection {
  ConfigSection::of::<SlackConfig>(LEGACY_KEYS)
}

#[cfg(test)]
mod tests {
  use charliebot_core::reply_to::Place;
  use serde_json::{Value, json};

  use super::SlackConfig;

  fn load(raw: Value) -> Result<SlackConfig, serde_json::Error> {
    serde_json::from_value(raw)
  }

  #[test]
  fn the_retired_colleague_key_fails_the_load() {
    let error = load(json!({"allowed_user_ids": ["U_OPERATOR"], "colleague_user_ids": ["U_PEER"]}))
      .expect_err("the retired colleague key is refused");
    assert!(error.to_string().contains("colleague_user_ids"), "{error}");
  }

  #[test]
  fn an_unset_auto_send_list_sends_only_public_channels_and_an_empty_one_sends_nothing() {
    assert_eq!(SlackConfig::default().auto_send_places, vec![Place::PublicChannel]);
    assert_eq!(
      load(json!({})).expect("an empty section loads").auto_send_places,
      vec![Place::PublicChannel]
    );
    let empty = load(json!({"auto_send_places": []})).expect("an empty list loads");
    assert!(empty.auto_send_places.is_empty());
  }
}
