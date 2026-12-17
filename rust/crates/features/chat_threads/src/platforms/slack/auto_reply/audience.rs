//! Who can read a conversation: a person outside the operator's company, or only the company. Each kind of conversation
//! carries its own sharing fields, so the rule reads the fields that the kind has. A conversation whose deciding field is
//! missing has an unknown audience, and the pipeline counts it as external.

use anyhow::{Context, Result};
use serde_json::Value;

use super::message;

/// The audience of a conversation as its fields show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
  /// Only the operator's company can read the conversation.
  Internal,
  /// A person outside the operator's company can read the conversation.
  External,
  /// The field that decides the audience is missing.
  Unknown,
}

/// The audience of a conversation object from `conversations.info`. A direct message carries `is_im`, `is_org_shared`
/// and `is_shared` and no `is_ext_shared`; a channel or a group carries `is_ext_shared`.
pub fn of_conversation(conversation: &Value) -> Audience {
  if flag(conversation, "is_im") == Some(true) {
    return of_direct_message(conversation);
  }
  match flag(conversation, "is_ext_shared") {
    Some(true) => Audience::External,
    Some(false) => Audience::Internal,
    None => Audience::Unknown,
  }
}

/// A direct message is the company's when it is shared across the org or not shared at all. One shared with another
/// workspace reaches a person outside the company.
fn of_direct_message(conversation: &Value) -> Audience {
  if flag(conversation, "is_org_shared") == Some(true) {
    return Audience::Internal;
  }
  match flag(conversation, "is_shared") {
    Some(false) => Audience::Internal,
    Some(true) => Audience::External,
    None => Audience::Unknown,
  }
}

/// Whether the asker is a guest of the operator's workspace or a user of another team. A user object carries both
/// fields, so they are read strictly.
pub fn asker_outside(user: &Value, operator_team: &str) -> Result<bool> {
  let guest = message::flag(user, "is_restricted")? || message::flag(user, "is_ultra_restricted")?;
  let team =
    user.get("team_id").and_then(Value::as_str).context("users.info user has no team_id")?;
  Ok(guest || team != operator_team)
}

fn flag(object: &Value, name: &str) -> Option<bool> {
  object.get(name).and_then(Value::as_bool)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::{Audience, of_conversation};

  #[test]
  fn a_direct_message_is_read_from_its_sharing_fields() {
    let colleague =
      json!({"is_im": true, "is_org_shared": true, "is_shared": true, "user": "U_TEST"});
    let outsider =
      json!({"is_im": true, "is_org_shared": false, "is_shared": true, "user": "U_TEST"});
    let unshared =
      json!({"is_im": true, "is_org_shared": false, "is_shared": false, "user": "U_TEST"});
    assert_eq!(of_conversation(&colleague), Audience::Internal);
    assert_eq!(of_conversation(&outsider), Audience::External);
    assert_eq!(of_conversation(&unshared), Audience::Internal);
  }

  #[test]
  fn a_conversation_missing_its_deciding_field_is_unknown() {
    assert_eq!(of_conversation(&json!({"is_im": true, "user": "U_TEST"})), Audience::Unknown);
    assert_eq!(
      of_conversation(&json!({"is_channel": true, "is_private": false})),
      Audience::Unknown
    );
  }

  #[test]
  fn a_channel_or_group_follows_its_external_shared_flag() {
    assert_eq!(
      of_conversation(&json!({"is_channel": true, "is_ext_shared": true})),
      Audience::External
    );
    assert_eq!(
      of_conversation(&json!({"is_mpim": true, "is_ext_shared": false})),
      Audience::Internal
    );
  }
}
