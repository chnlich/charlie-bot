//! The `feishu:` config section: the allow-list of the people who may summon the bot.

use indexmap::IndexMap;

use charliebot_core::config::{ConfigSection, SectionModel};
use serde::{Deserialize, Serialize};

use crate::platforms::feishu::package::NAME;

/// The `feishu:` section. `allowed_users` maps a Feishu open_id to the person that account belongs to; only a listed
/// sender may summon the bot. The first entry is the operator a session's direct message goes to. An empty map leaves the Feishu feature unconfigured.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FeishuConfig {
  #[serde(default)]
  pub allowed_users: IndexMap<String, String>,
}

impl SectionModel for FeishuConfig {
  const KEY: &'static str = NAME;
}

pub fn section() -> ConfigSection {
  ConfigSection::of::<FeishuConfig>(&[])
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_yaml::Value;

  #[test]
  fn a_host_config_with_allowed_users_still_parses() {
    let raw: Value = serde_yaml::from_str(
      "allowed_users:\n  ou_0000000000000000000000000000000000000001: tester\n",
    )
    .unwrap();
    let section = (section().parse)(&raw).unwrap();
    let settings = section.downcast_ref::<FeishuConfig>().unwrap();
    let listed = settings.allowed_users.get("ou_0000000000000000000000000000000000000001");
    assert_eq!(listed.map(String::as_str), Some("tester"));
  }

  #[test]
  fn an_unknown_key_is_refused() {
    let raw: Value = serde_yaml::from_str("owners: {}\n").unwrap();
    assert!((section().parse)(&raw).is_err());
  }
}
