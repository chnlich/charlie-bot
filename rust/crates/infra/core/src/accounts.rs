//! The `accounts:` config section: the personal-subscription logins that the backends run under.
//!
//! `accounts.claude` lists the Claude Code logins. Each `cc-claude` option names the one login it runs on, and a pool of
//! options chooses between logins. `accounts.claude_compaction` holds the master session's compaction thresholds.
//! `accounts.codex` lists the Codex logins beyond the default home `~/.codex`, whose label is `main`. A `codex` option
//! without `account` runs on that default. `accounts.antigravity` lists the Antigravity logins beyond the default gemini
//! directory `~/.gemini`, under the same rules. The loader refuses a list whose labels or config directories repeat.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use crate::config::{SectionError, parse_section_value};
use crate::paths;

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

/// One Codex login beyond the default home.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexAccount {
  /// The login's name, which the `account` of a `codex` option names.
  pub label: String,
  /// The login's `CODEX_HOME`, `~` expanded.
  pub config_dir: String,
}

/// One Antigravity login beyond the default gemini directory.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AntigravityAccount {
  /// The login's name, which the `account` of an `antigravity` option names.
  pub label: String,
  /// The login's gemini directory, `~` expanded: the `--gemini-dir` its `agy` runs take.
  pub config_dir: PathBuf,
}

/// The `account` key of a `backends.options[]` entry: the label of the one login the option runs on, from
/// `accounts.claude` for a `cc-claude` option and from `accounts.codex` for a `codex` option. The option is one
/// account; a pool chooses between accounts by choosing among options.
pub const ACCOUNT_KEY: &str = "account";

/// The label of a provider's default login, the one its config does not list, which `accounts.codex` cannot reuse. A
/// quota source gives the account this label, and the label and its provider form the `<provider>:<label>` cache key
/// of the account.
pub const DEFAULT_ACCOUNT_LABEL: &str = "main";

/// The default Codex home, which `accounts.codex` cannot list.
const CODEX_DEFAULT_DIR: &str = "~/.codex";

/// The name of the per-user gemini directory under HOME. It is the default Antigravity
/// login's directory, which `accounts.antigravity` cannot list.
pub const GEMINI_DIR_NAME: &str = ".gemini";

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

/// The `accounts:` config section: the logins that `cc-claude` and `codex` backend options draw from.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountsConfig {
  /// The accounts a host runs Claude Code under. Each `cc-claude` option names one of them with its `account`.
  #[serde(default)]
  pub claude: Vec<ClaudeAccount>,
  /// The master session's compaction thresholds. A key the host omits takes the struct's default.
  #[serde(default)]
  pub claude_compaction: ClaudeCompactionConfig,
  /// The Codex logins beyond `~/.codex`. A `codex` option names one of them with its `account`.
  #[serde(default)]
  pub codex: Vec<CodexAccount>,
  /// The Antigravity logins beyond `~/.gemini`. An `antigravity` option names one of them with its `account`.
  #[serde(default)]
  pub antigravity: Vec<AntigravityAccount>,
}

/// Parse the raw `accounts:` mapping. An omitted key arrives as an empty mapping, which yields the defaults.
pub fn parse_accounts(raw: &Value) -> Result<AccountsConfig, SectionError> {
  let mut accounts: AccountsConfig = parse_section_value(raw.clone())?;
  for account in &mut accounts.codex {
    account.config_dir = paths::expanduser(&account.config_dir);
  }
  for account in &mut accounts.antigravity {
    account.config_dir = paths::expanduser(&account.config_dir.to_string_lossy()).into();
  }
  Ok(accounts)
}

/// Render the section as the model dumps it (`charliebot config get accounts`).
pub fn dump_accounts(accounts: &AccountsConfig) -> Result<serde_json::Value, String> {
  serde_json::to_value(accounts).map_err(|error| error.to_string())
}

/// The checks every config load runs on the accounts: labels and config directories are unique within each list, and
/// `accounts.codex` and `accounts.antigravity` reuse neither their default login's label nor its home.
pub fn check_accounts(accounts: &AccountsConfig) -> Result<(), String> {
  let claude = &accounts.claude;
  check_unique("claude", claude.iter().map(|account| account.label.as_str()), "label")?;
  check_unique(
    "claude",
    claude.iter().map(|account| account.config_dir.as_str()),
    CONFIG_DIR_FIELD,
  )?;
  check_extra_logins("codex", &accounts.codex, CODEX_DEFAULT_DIR)?;
  for login in &accounts.antigravity {
    if login.label.trim().is_empty() {
      return Err("accounts.antigravity requires a nonempty label".into());
    }
    if !login.config_dir.is_absolute() {
      return Err("accounts.antigravity requires an absolute config_dir after ~ expansion".into());
    }
  }
  check_extra_logins("antigravity", &accounts.antigravity, &format!("~/{GEMINI_DIR_NAME}"))?;
  Ok(())
}

/// The checks one list of logins beyond a provider's default home shares: unique labels, unique directories compared
/// as paths, and neither the default label nor the default home.
fn check_extra_logins<T>(list: &str, logins: &[T], default_dir: &str) -> Result<(), String>
where
  T: ExtraLogin,
{
  check_unique(list, logins.iter().map(ExtraLogin::label), "label")?;
  // A trailing slash names the same directory, so directories compare as paths.
  let default_home = paths::expanduser(default_dir);
  let mut dirs = HashSet::from([Path::new(&default_home)]);
  for login in logins {
    if login.label() == DEFAULT_ACCOUNT_LABEL {
      return Err(format!(
        "accounts.{list}: the label '{DEFAULT_ACCOUNT_LABEL}' names the default login {default_dir}"
      ));
    }
    let dir = login.config_dir();
    if !dirs.insert(dir) {
      return Err(if dir == Path::new(&default_home) {
        format!(
          "accounts.{list}: login '{}' has the {CONFIG_DIR_FIELD} {default_dir}, which is the default login",
          login.label()
        )
      } else {
        format!(
          "accounts.{list} lists two logins with the same {CONFIG_DIR_FIELD} '{}'",
          dir.display()
        )
      });
    }
  }
  Ok(())
}

/// The label and config directory one `accounts.<provider>` entry carries.
trait ExtraLogin {
  fn label(&self) -> &str;
  fn config_dir(&self) -> &Path;
}

impl ExtraLogin for CodexAccount {
  fn label(&self) -> &str {
    &self.label
  }
  fn config_dir(&self) -> &Path {
    Path::new(&self.config_dir)
  }
}

impl ExtraLogin for AntigravityAccount {
  fn label(&self) -> &str {
    &self.label
  }
  fn config_dir(&self) -> &Path {
    &self.config_dir
  }
}

/// Refuse a value that two logins of `accounts.<list>` share under `field`.
fn check_unique<'a>(
  list: &str,
  values: impl Iterator<Item = &'a str>,
  field: &str,
) -> Result<(), String> {
  let mut seen = HashSet::new();
  for value in values {
    if !seen.insert(value) {
      return Err(format!("accounts.{list} lists two logins with the same {field} '{value}'"));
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
    ConfigSchema { sections: Vec::new(), backend_types: vec![backend_types::CC_CLAUDE] }
  }

  fn with_option(accounts_yaml: &str) -> String {
    format!(
      "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\n      billing: payg\n{accounts_yaml}"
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
  fn codex_logins_expand_their_home_and_refuse_repeats_and_the_default_login() {
    let cfg =
      load("accounts:\n  codex:\n    - {label: second, config_dir: ~/.codex-second}\n").unwrap();
    assert_eq!(cfg.accounts.codex[0].config_dir, paths::expanduser("~/.codex-second"));
    let without = load("server:\n  port: 18499\n").unwrap();
    assert_eq!(dump_accounts(&without.accounts).unwrap()["codex"], serde_json::json!([]));

    for (logins, expected) in [
      ("{label: a, config_dir: /s/a}, {label: a, config_dir: /s/b}", "same label 'a'"),
      ("{label: a, config_dir: /s/a}, {label: b, config_dir: /s/a/}", "same config_dir"),
      ("{label: main, config_dir: /s/a}", "label 'main'"),
      ("{label: a, config_dir: ~/.codex}", "which is the default login"),
    ] {
      let error = load(&format!("accounts:\n  codex: [{logins}]\n")).unwrap_err().to_string();
      assert!(error.contains("accounts.codex") && error.contains(expected), "{error}");
    }
  }

  #[test]
  fn antigravity_logins_expand_their_home_and_refuse_repeats_and_the_default_login() {
    let cfg =
      load("accounts:\n  antigravity:\n    - {label: second, config_dir: ~/.gemini-second}\n")
        .unwrap();
    assert_eq!(
      cfg.accounts.antigravity[0],
      AntigravityAccount {
        label: "second".into(),
        config_dir: paths::expanduser("~/.gemini-second").into()
      }
    );
    let mut option = load(&with_option("")).unwrap().backends.options.remove(0);
    option.backend_type = backend_types::ANTIGRAVITY.into();
    assert_eq!(cfg.antigravity_option_account(&option), None);
    option.type_fields.insert(ACCOUNT_KEY.into(), "second".into());
    assert_eq!(cfg.antigravity_option_account(&option), Some("second"));
    option.backend_type = backend_types::CODEX.into();
    assert_eq!(cfg.antigravity_option_account(&option), None);
    let without = load("server:\n  port: 18499\n").unwrap();
    assert_eq!(dump_accounts(&without.accounts).unwrap()["antigravity"], serde_json::json!([]));

    for (logins, expected) in [
      ("{label: '', config_dir: /s/a}", "nonempty label"),
      ("{label: a, config_dir: /s/a}, {label: a, config_dir: /s/b}", "same label 'a'"),
      ("{label: a, config_dir: /s/a}, {label: b, config_dir: /s/a/}", "same config_dir"),
      ("{label: main, config_dir: /s/a}", "label 'main'"),
      ("{label: a, config_dir: ~/.gemini}", "which is the default login"),
    ] {
      let error = load(&format!("accounts:\n  antigravity: [{logins}]\n")).unwrap_err().to_string();
      assert!(error.contains("accounts.antigravity") && error.contains(expected), "{error}");
    }
  }

  #[test]
  fn unsupported_account_fields_fail_the_load() {
    let config =
      "accounts:\n  claude:\n    - {label: a, config_dir: /synthetic/a}\n  unsupported: {}\n";
    let error = load(&with_option(config)).unwrap_err().to_string();
    assert!(error.contains("unsupported"), "{error}");
  }
}
