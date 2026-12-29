//! `feishu.allowed_users` names the people who may summon the bot. `is_operator` answers whether a sender is one of
//! them, `operator_ids` lists them, and `has_operator` answers whether one of them is among a member list the caller
//! fetched. The reply side reads the group's member list fresh on every call and keeps nothing, so a membership change
//! is seen on the next call.

use indexmap::IndexMap;

use anyhow::Context;
use charliebot_services::FeatureContext;

use crate::platforms::feishu::config::FeishuConfig;
use crate::platforms::feishu::members::ChatMember;
use crate::platforms::feishu::package::NAME;

/// Whether a person `allowed` (the `feishu.allowed_users` map, open_id → name) names is among the fetched `members`.
pub(crate) fn has_operator(members: &[ChatMember], allowed: &IndexMap<String, String>) -> bool {
  members.iter().any(|member| allowed.contains_key(&member.open_id))
}

/// Whether `sender` is one of the operator's Feishu users (`allowed_users`).
pub(crate) fn is_operator(features: &FeatureContext, sender: &str) -> anyhow::Result<bool> {
  let config = features.config.get().context("load config")?;
  Ok(config.section::<FeishuConfig>(NAME).allowed_users.contains_key(sender))
}

/// The operator's Feishu users (`allowed_users`).
pub(crate) fn operator_ids(features: &FeatureContext) -> anyhow::Result<Vec<String>> {
  let config = features.config.get().context("load config")?;
  Ok(config.section::<FeishuConfig>(NAME).allowed_users.keys().cloned().collect())
}

#[cfg(test)]
mod tests {
  use super::*;

  const LISTED: &str = "ou_synthetic_listed";
  const OTHER: &str = "ou_synthetic_other";

  fn allowed() -> IndexMap<String, String> {
    IndexMap::from([(LISTED.to_string(), "Listed".to_string())])
  }

  fn member(open_id: &str) -> ChatMember {
    ChatMember { open_id: open_id.to_string(), name: "synthetic".to_string() }
  }

  #[test]
  fn a_listed_person_among_the_members_answers_true() {
    let members = vec![member(OTHER), member(LISTED)];
    assert!(has_operator(&members, &allowed()));
  }

  #[test]
  fn a_member_list_without_a_listed_person_answers_false() {
    let members = vec![member(OTHER)];
    assert!(!has_operator(&members, &allowed()));
    assert!(!has_operator(&[], &allowed()));
  }
}
