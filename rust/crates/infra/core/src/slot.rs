//! The flat slot: one executable choice, a backend option paired with the account it runs under, and the quota buckets
//! whose usage and cooldowns constrain it.
//!
//! A bucket key is a JSON map key in `state/quota_ledger.json`, so each key has one canonical text form:
//! `account:<provider>:<account>:<scope>`, `option:<option_id>` or `endpoint:<provider>:<endpoint>`. Each part of that
//! text is non-empty and holds no `:`, so the text parses back to the same key.

use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// One executable slot: a configured backend option paired with the account it runs under.
///
/// An option whose provider lists accounts yields one slot per account, carrying that account's label. An option that
/// draws on no account yields one slot with no label.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct Slot {
  /// The `backends.options` id that the slot runs.
  pub option_id: String,
  /// The account label that the slot runs under, or `None` for an option that draws on no account.
  pub account_label: Option<String>,
}

/// One quota or cooldown resource that slots draw on. Options that share a subscription quota share its bucket.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum QuotaBucketKey {
  /// A quota of one login. `provider` names the subscription provider, `account` the login's label, and `scope` the
  /// part of the login the quota covers: `*` for the whole login, or a model family or a model group.
  Account { provider: String, account: String, scope: String },
  /// The cooldown of one option that draws on no account quota, such as a pay-as-you-go option.
  Option { option_id: String },
  /// A cooldown or backoff of one endpoint of a provider, such as the OAuth refresh endpoint that Claude logins share.
  Endpoint { provider: String, endpoint: String },
}

impl QuotaBucketKey {
  /// The canonical text of the key. Fails when a part is empty or holds a `:`, since the text would not parse back.
  pub fn canonical(&self) -> Result<String, String> {
    match self {
      Self::Account { provider, account, scope } => {
        Ok(format!("account:{}:{}:{}", part(provider)?, part(account)?, part(scope)?))
      }
      Self::Option { option_id } => Ok(format!("option:{}", part(option_id)?)),
      Self::Endpoint { provider, endpoint } => {
        Ok(format!("endpoint:{}:{}", part(provider)?, part(endpoint)?))
      }
    }
  }

  /// The key whose canonical text is `text`. Fails on a text that does not name a key of either form.
  pub fn parse(text: &str) -> Result<Self, String> {
    if let Some(rest) = text.strip_prefix("account:") {
      return match rest.splitn(3, ':').collect::<Vec<_>>().as_slice() {
        [provider, account, scope] => Ok(Self::Account {
          provider: part(provider)?.to_string(),
          account: part(account)?.to_string(),
          scope: part(scope)?.to_string(),
        }),
        _ => Err(format!("quota bucket key {text:?} is not account:<provider>:<account>:<scope>")),
      };
    }
    if let Some(rest) = text.strip_prefix("endpoint:") {
      return match rest.splitn(2, ':').collect::<Vec<_>>().as_slice() {
        [provider, endpoint] => Ok(Self::Endpoint {
          provider: part(provider)?.to_string(),
          endpoint: part(endpoint)?.to_string(),
        }),
        _ => Err(format!("quota bucket key {text:?} is not endpoint:<provider>:<endpoint>")),
      };
    }
    match text.strip_prefix("option:") {
      Some(option_id) => Ok(Self::Option { option_id: part(option_id)?.to_string() }),
      None => {
        Err(format!("quota bucket key {text:?} starts with none of account:, option: or endpoint:"))
      }
    }
  }
}

/// A part of a canonical key, checked so that the key text parses back to the same parts.
fn part(value: &str) -> Result<&str, String> {
  if value.is_empty() || value.contains(':') {
    return Err(format!("quota bucket key part {value:?} is empty or holds ':'"));
  }
  Ok(value)
}

impl Serialize for QuotaBucketKey {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&self.canonical().map_err(S::Error::custom)?)
  }
}

impl<'de> Deserialize<'de> for QuotaBucketKey {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    let text = String::deserialize(deserializer)?;
    Self::parse(&text).map_err(D::Error::custom)
  }
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;

  use super::*;

  fn account(provider: &str, account: &str, scope: &str) -> QuotaBucketKey {
    QuotaBucketKey::Account {
      provider: provider.to_string(),
      account: account.to_string(),
      scope: scope.to_string(),
    }
  }

  #[test]
  fn each_key_form_round_trips_through_its_canonical_text() {
    let family = account("claude", "ext-2", "opus");
    assert_eq!(family.canonical().unwrap(), "account:claude:ext-2:opus");
    assert_eq!(QuotaBucketKey::parse("account:claude:ext-2:opus").unwrap(), family);

    let option = QuotaBucketKey::Option { option_id: "opus-aigw".to_string() };
    assert_eq!(option.canonical().unwrap(), "option:opus-aigw");
    assert_eq!(QuotaBucketKey::parse("option:opus-aigw").unwrap(), option);
  }

  #[test]
  fn keys_serve_as_json_map_keys_in_both_directions() {
    let mut buckets = BTreeMap::new();
    buckets.insert(account("claude", "ext-2", "*"), 1_u32);
    buckets.insert(QuotaBucketKey::Option { option_id: "opus-aigw".to_string() }, 2);

    let text = serde_json::to_string(&buckets).unwrap();
    assert!(text.contains("\"account:claude:ext-2:*\":1"), "{text}");
    assert!(text.contains("\"option:opus-aigw\":2"), "{text}");
    assert_eq!(serde_json::from_str::<BTreeMap<QuotaBucketKey, u32>>(&text).unwrap(), buckets);
  }

  #[test]
  fn a_part_with_a_colon_or_an_empty_part_fails_to_serialize_and_to_parse() {
    assert!(account("claude", "a:b", "*").canonical().is_err());
    assert!(serde_json::to_string(&account("claude", "", "*")).is_err());
    assert!(
      QuotaBucketKey::parse("account:claude:a:b:*").is_err(),
      "a colon in the scope is refused"
    );
    assert!(QuotaBucketKey::parse("account:claude:main:").is_err(), "an empty scope is refused");
    assert!(QuotaBucketKey::parse("option:").is_err(), "an empty option id is refused");
  }

  #[test]
  fn a_text_of_neither_form_or_with_a_missing_part_fails_to_parse() {
    assert!(QuotaBucketKey::parse("account:claude:main").is_err());
    assert!(QuotaBucketKey::parse("bucket:claude:main:*").is_err());
    assert!(serde_json::from_str::<QuotaBucketKey>("\"option\"").is_err());
  }

  #[test]
  fn an_endpoint_key_round_trips_and_refuses_an_empty_or_colon_part() {
    let refresh =
      QuotaBucketKey::Endpoint { provider: "claude".into(), endpoint: "oauth_refresh".into() };
    assert_eq!(refresh.canonical().unwrap(), "endpoint:claude:oauth_refresh");
    assert_eq!(QuotaBucketKey::parse("endpoint:claude:oauth_refresh").unwrap(), refresh);

    assert!(QuotaBucketKey::parse("endpoint:claude").is_err(), "an endpoint names both parts");
    assert!(
      QuotaBucketKey::parse("endpoint:claude:a:b").is_err(),
      "a colon in the endpoint is refused"
    );
    assert!(
      QuotaBucketKey::parse("endpoint::oauth_refresh").is_err(),
      "an empty provider is refused"
    );
    assert!(
      QuotaBucketKey::Endpoint { provider: "claude".into(), endpoint: "".into() }
        .canonical()
        .is_err()
    );
  }
}
