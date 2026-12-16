//! The `web_reply:` config section: the opt-in text-basis checks. Unset, every check is off and no reply or status write
//! changes.

use charliebot_core::config::{CharlieBotConfig, ConfigSection, SectionModel};
use charliebot_core::event_types;
use serde::{Deserialize, Serialize};

/// The registered config section of the web reply package.
pub const CONFIG_SECTION: &str = event_types::WEB_REPLY;

/// The `web_reply:` config section.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebReplyConfig {
  #[serde(default)]
  pub basis_checks: BasisChecksConfig,
}

/// The text-basis checks a deployment opts into. Every field defaults to off.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BasisChecksConfig {
  /// Whether a new or changed Waiting on you item must cite a resolvable basis in its context, and whether a status
  /// read marks each item whose cited rule file changed after the item's `since`.
  #[serde(default)]
  pub require_waiting_basis: bool,
  /// Reply phrases that need a basis reference in the same reply. An ASCII phrase matches case-insensitively; any other
  /// phrase matches as a literal substring.
  #[serde(default)]
  pub reply_basis_phrases: Vec<String>,
  /// Reply rules: a reply that matches one of a rule's triggers must carry `<required_prefix>:` followed by content.
  #[serde(default)]
  pub reply_marker_rules: Vec<ReplyMarkerRule>,
}

/// One reply marker rule: the triggers that call for the marker, and the marker's prefix.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyMarkerRule {
  pub triggers: Vec<String>,
  pub required_prefix: String,
}

impl SectionModel for WebReplyConfig {
  const KEY: &'static str = CONFIG_SECTION;
}

/// The registered `web_reply:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<WebReplyConfig>(&[])
}

/// The basis checks of the loaded config.
pub fn basis_checks(config: &CharlieBotConfig) -> &BasisChecksConfig {
  &config.section::<WebReplyConfig>(CONFIG_SECTION).basis_checks
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_omitted_section_turns_every_check_off() {
    let parsed: WebReplyConfig = serde_json::from_str("{}").expect("an empty section parses");
    assert_eq!(parsed, WebReplyConfig::default());
    assert!(!parsed.basis_checks.require_waiting_basis);
    assert!(parsed.basis_checks.reply_basis_phrases.is_empty());
    assert!(parsed.basis_checks.reply_marker_rules.is_empty());
  }

  #[test]
  fn an_unknown_key_refuses_the_section() {
    assert!(serde_json::from_str::<WebReplyConfig>(r#"{"basis_checks": {"unknown": true}}"#).is_err());
  }
}
