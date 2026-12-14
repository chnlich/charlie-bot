//! The `accounts:` config section: the personal-subscription logins that the backends run under.
//!
//! `accounts.claude` lists the Claude Code logins. Each `cc-claude` option names the one login it runs on, and a pool of
//! options chooses between logins. `accounts.claude_compaction` holds the master session's compaction thresholds. The
//! loader refuses a list whose labels or config directories repeat.

use std::collections::HashSet;

use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

/// The `accounts:` config section key.
pub const ACCOUNTS_SECTION_KEY: &str = "accounts";

/// The key of a Claude login's config directory. It names the `config_dir` of `accounts.claude` and the same key in the
/// launch object that carries the login and in the login-required event. Code that spells the key uses this constant.
pub const CONFIG_DIR_FIELD: &str = "config_dir";

/// One Claude Code login that a session can run under.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeAccount {
  /// The account's name, which the `account` of a `cc-claude` option names.
  pub label: String,
  /// The account's Claude config directory, `~` expanded. The account can log in while this directory's
  /// `.credentials.json` holds a `claudeAiOauth.accessToken`.
  pub config_dir: String,
}

/// The compaction thresholds of a master session, in context tokens: a reading at or above a threshold starts that
/// compaction.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeCompactionConfig {
  /// The relay compaction's threshold. A fable master relay turn at or above it compacts its transcript before the
  /// turn runs.
  #[serde(default = "default_relay_tokens", deserialize_with = "positive_tokens")]
  pub relay_tokens: u64,
  /// The cold-cache compaction's threshold. A resumed fable master session at or above it compacts when its cache
  /// expired, one hour after the last request.
  #[serde(default = "default_expired_cache_tokens", deserialize_with = "positive_tokens")]
  pub expired_cache_tokens: u64,
  /// The idle compaction's threshold. An idle master session at or above it compacts about 54 minutes after its
  /// last turn.
  #[serde(default = "default_idle_tokens", deserialize_with = "positive_tokens")]
  pub idle_tokens: u64,
  /// The model families the relay and cold-cache compactions apply to, such as `fable`. No default: an unset list
  /// with `backends.calls.compaction` set fails the compaction and names this key.
  #[serde(default)]
  pub families: Option<Vec<String>>,
}

impl Default for ClaudeCompactionConfig {
  fn default() -> Self {
    Self {
      relay_tokens: default_relay_tokens(),
      expired_cache_tokens: default_expired_cache_tokens(),
      idle_tokens: default_idle_tokens(),
      families: None,
    }
  }
}

fn default_relay_tokens() -> u64 {
  100_000
}

fn default_expired_cache_tokens() -> u64 {
  50_000
}

fn default_idle_tokens() -> u64 {
  100_000
}

fn positive_tokens<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
  D: Deserializer<'de>,
{
  let value = u64::deserialize(deserializer)?;
  if value == 0 {
    return Err(serde::de::Error::custom("must be greater than 0"));
  }
  Ok(value)
}

/// The `accounts:` config section: the Claude Code logins a `cc-claude` backend option draws from.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountsConfig {
  /// The accounts a host runs Claude Code under. Each `cc-claude` option names one of them with its `account`.
  #[serde(default)]
  pub claude: Vec<ClaudeAccount>,
  /// The master session's compaction thresholds. A key the host omits takes the struct's default.
  #[serde(default)]
  pub claude_compaction: ClaudeCompactionConfig,
}

/// Parse the raw `accounts:` mapping. An omitted key arrives as an empty mapping, which yields the defaults.
pub fn parse_accounts(raw: &Value) -> Result<AccountsConfig, String> {
  serde_yaml::from_value(raw.clone()).map_err(|error| error.to_string())
}

/// Render the section as the model dumps it (`charliebot config get accounts`).
pub fn dump_accounts(accounts: &AccountsConfig) -> Result<serde_json::Value, String> {
  serde_json::to_value(accounts).map_err(|error| error.to_string())
}

/// The checks every config load runs on the accounts: labels and config directories are unique across `accounts.claude`.
pub fn check_accounts(accounts: &AccountsConfig) -> Result<(), String> {
  check_unique(accounts.claude.iter().map(|account| account.label.as_str()), "label")?;
  check_unique(accounts.claude.iter().map(|account| account.config_dir.as_str()), CONFIG_DIR_FIELD)
}

/// Refuse a value that two logins of `accounts.claude` share under `field`.
fn check_unique<'a>(values: impl Iterator<Item = &'a str>, field: &str) -> Result<(), String> {
  let mut seen = HashSet::new();
  for value in values {
    if !seen.insert(value) {
      return Err(format!("accounts.claude lists two logins with the same {field} '{value}'"));
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::backend_types;
  use crate::config::{CharlieBotConfig, ConfigError, ConfigSchema, load_config};

  /// Load `config.yaml` with one `cc-claude` backend option and the given extra top-level text.
  fn load(config_yaml: &str) -> Result<CharlieBotConfig, ConfigError> {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), config_yaml).unwrap();
    load_config(home.path(), &schema())
  }

  fn schema() -> ConfigSchema {
    ConfigSchema {
      sections: Vec::new(),
      legacy_keys: Vec::new(),
      backend_types: vec![backend_types::CC_CLAUDE],
    }
  }

  fn with_option(accounts_yaml: &str) -> String {
    format!(
      "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\n{accounts_yaml}"
    )
  }

  #[test]
  fn existing_claude_logins_and_compaction_load_verbatim() {
    let yaml = "accounts:\n  claude:\n    - {label: main, config_dir: ~/.claude}\n    - {label: ext-1, config_dir: ~/.claude-ext-1}\n  claude_compaction:\n    families: [fable]\n    relay_tokens: 90000\n";
    let cfg = load(&with_option(yaml)).unwrap();
    assert_eq!(cfg.accounts.claude.len(), 2);
    assert_eq!(
      cfg.accounts.claude[1],
      ClaudeAccount { label: "ext-1".into(), config_dir: "~/.claude-ext-1".into() }
    );
    assert_eq!(cfg.accounts.claude_compaction.relay_tokens, 90_000);
    assert_eq!(cfg.accounts.claude_compaction.expired_cache_tokens, 50_000);
    assert_eq!(
      cfg.accounts.claude_compaction.families.as_deref(),
      Some(&["fable".to_string()][..])
    );
    let dumped = dump_accounts(&cfg.accounts).unwrap();
    assert_eq!(dumped["claude"][0]["label"], "main");
    assert_eq!(dumped["claude_compaction"]["idle_tokens"], 100_000);
  }

  #[test]
  fn an_omitted_accounts_section_loads_as_the_defaults() {
    let cfg = load("server:\n  port: 18499\n").unwrap();
    assert_eq!(cfg.accounts, AccountsConfig::default());
    assert_eq!(cfg.accounts.claude_compaction.relay_tokens, 100_000);
  }

  #[test]
  fn a_duplicate_label_or_config_dir_fails_the_load() {
    let same_label = "accounts:\n  claude:\n    - {label: main, config_dir: /synthetic/a}\n    - {label: main, config_dir: /synthetic/b}\n";
    let error = load(&with_option(same_label)).unwrap_err().to_string();
    assert!(error.contains("two logins with the same label 'main'"), "{error}");

    let same_dir = "accounts:\n  claude:\n    - {label: a, config_dir: /synthetic/a}\n    - {label: b, config_dir: /synthetic/a}\n";
    let error = load(&with_option(same_dir)).unwrap_err().to_string();
    assert!(error.contains("two logins with the same config_dir '/synthetic/a'"), "{error}");
  }

  #[test]
  fn unsupported_account_fields_fail_the_load() {
    let config =
      "accounts:\n  claude:\n    - {label: a, config_dir: /synthetic/a}\n  unsupported: {}\n";
    let error = load(&with_option(config)).unwrap_err().to_string();
    assert!(error.contains("unsupported"), "{error}");
  }

  #[test]
  fn the_retired_top_level_claude_keys_still_name_their_new_location() {
    let error =
      load("claude_accounts:\n  - {label: a, config_dir: /synthetic/a}\n").unwrap_err().to_string();
    assert!(error.contains("claude_accounts -> accounts.claude"), "{error}");
  }
}
