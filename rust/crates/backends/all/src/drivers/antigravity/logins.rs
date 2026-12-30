//! The Antigravity logins of a host: the default gemini directory `~/.gemini`, labeled `main`, and the
//! `accounts.antigravity` entries, each a `--gemini-dir` an `agy acp` spawn takes.

use std::path::{Path, PathBuf};

use charliebot_agents::cli_base::CliHost;
use charliebot_core::accounts::{ACCOUNT_KEY, DEFAULT_ACCOUNT_LABEL};
use charliebot_core::backend_types;
use charliebot_core::config::{BackendOption, CharlieBotConfig};

use super::options;

/// The env var that makes agy keep its OAuth token in `<gemini dir>/antigravity-cli/` as a file. An
/// `accounts.antigravity` login's spawn sets it, so the token lands where `agy usage` and the credentials check read
/// it; the default login's keyring entry already serves `~/.gemini`.
pub(crate) const FORCE_FILE_TOKEN_STORAGE: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";

pub fn file_token_storage_env() -> [(String, String); 1] {
  [(FORCE_FILE_TOKEN_STORAGE.into(), "1".into())]
}

/// The name of the per-user gemini directory under HOME.
pub const GEMINI_DIR_NAME: &str = ".gemini";
/// The CLI-data directory under the gemini dir that holds the OAuth token and the skills.
const CLI_DIR_NAME: &str = "antigravity-cli";
/// The OAuth token file under `<gemini dir>/antigravity-cli/`.
const OAUTH_TOKEN_FILE: &str = "antigravity-oauth-token";

/// One Antigravity login: its label and its gemini directory.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Login {
  /// The label a slot and a quota bucket carry. `main` is the default directory's.
  pub label: String,
  /// The login's gemini directory, the value its `agy acp --gemini-dir` takes.
  pub gemini_dir: PathBuf,
}

impl Login {
  /// Whether this is the default login, whose `agy` runs take no `--gemini-dir`.
  pub fn is_default(&self) -> bool {
    self.label == DEFAULT_ACCOUNT_LABEL
  }

  /// `<gemini dir>/antigravity-cli/antigravity-oauth-token`, the file whose presence says the login is signed in.
  pub fn token_path(&self) -> PathBuf {
    self.gemini_dir.join(CLI_DIR_NAME).join(OAUTH_TOKEN_FILE)
  }
}

/// The default login's gemini dir: `<home>/.gemini`.
pub fn default_home(host: &CliHost) -> PathBuf {
  host.home.join(GEMINI_DIR_NAME)
}

/// Every login of the config: the default first, then `accounts.antigravity` in config order.
pub fn all(cfg: &CharlieBotConfig, default_dir: PathBuf) -> Vec<Login> {
  let mut logins =
    vec![Login { label: DEFAULT_ACCOUNT_LABEL.to_string(), gemini_dir: default_dir }];
  logins.extend(
    cfg.accounts.antigravity.iter().map(|account| Login {
      label: account.label.clone(),
      gemini_dir: account.config_dir.clone(),
    }),
  );
  logins
}

/// The login `option` runs on: the `accounts.antigravity` entry its `account` names, else the default login. A label
/// the list lacks fails.
pub fn option_login(
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  default_dir: &Path,
) -> anyhow::Result<Login> {
  if let Some(label) = cfg.antigravity_option_account(option)
    && let Some(account) = cfg.accounts.antigravity.iter().find(|entry| entry.label == label)
  {
    return Ok(Login { label: account.label.clone(), gemini_dir: account.config_dir.clone() });
  }
  if let Some(label) = option.type_fields.get(ACCOUNT_KEY).filter(|label| !label.is_null()) {
    anyhow::bail!(
      "backend {:?} names account {label:?}, which accounts.antigravity does not list",
      option.id
    );
  }
  Ok(Login { label: DEFAULT_ACCOUNT_LABEL.to_string(), gemini_dir: default_dir.to_path_buf() })
}

/// The config check that every `account` of an `antigravity` option names a login of `accounts.antigravity`. The error
/// names the option id and the label.
pub fn check_option_accounts(cfg: &CharlieBotConfig) -> Result<(), String> {
  let agy_options =
    cfg.backends.options.iter().filter(|option| option.backend_type == backend_types::ANTIGRAVITY);
  for option in agy_options {
    let Some(label) = options::parse(&option.type_fields)?.account else { continue };
    if !cfg.accounts.antigravity.iter().any(|entry| entry.label == label) {
      return Err(format!(
        "backends.options: backend {:?} names account {label:?}, which accounts.antigravity does not list",
        option.id
      ));
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use charliebot_core::accounts::AntigravityAccount;
  use charliebot_core::test_support::synthetic_config;
  use serde_yaml::Value;

  use super::*;
  use crate::shared::test_support::backend_option;

  const HOME: &str = "/synthetic/home";

  fn host() -> CliHost {
    CliHost { path: String::new(), home: HOME.into() }
  }

  fn option_with_account(id: &str, account: Option<&str>) -> BackendOption {
    let mut option = backend_option(id, options::TYPE_NAME, "gemini-3-pro", None);
    if let Some(account) = account {
      option.type_fields.insert(Value::String(ACCOUNT_KEY.to_string()), account.into());
    }
    option
  }

  fn config_with(entries: Vec<AntigravityAccount>) -> CharlieBotConfig {
    let mut cfg = synthetic_config(HOME);
    cfg.accounts.antigravity = entries;
    cfg
  }

  #[test]
  fn the_default_login_is_main_under_dot_gemini() {
    let cfg = synthetic_config(HOME);
    let logins = all(&cfg, default_home(&host()));
    assert_eq!(logins.len(), 1);
    assert_eq!(logins[0].label, "main");
    assert_eq!(logins[0].gemini_dir, PathBuf::from("/synthetic/home/.gemini"));
    assert!(logins[0].is_default());
    assert_eq!(
      logins[0].token_path(),
      PathBuf::from("/synthetic/home/.gemini/antigravity-cli/antigravity-oauth-token")
    );
  }

  #[test]
  fn accounts_antigravity_logins_follow_the_default_one() {
    let cfg = config_with(vec![
      AntigravityAccount { label: "second".into(), config_dir: "/synthetic/gemini-two".into() },
      AntigravityAccount { label: "third".into(), config_dir: "/synthetic/gemini-three".into() },
    ]);
    let logins = all(&cfg, default_home(&host()));
    let labels: Vec<&str> = logins.iter().map(|login| login.label.as_str()).collect();
    assert_eq!(labels, vec!["main", "second", "third"]);
  }

  #[test]
  fn an_option_without_account_runs_on_the_default_login() {
    let cfg = config_with(vec![AntigravityAccount {
      label: "second".into(),
      config_dir: "/synthetic/gemini-two".into(),
    }]);
    let option = option_with_account("agy", None);
    let login = option_login(&cfg, &option, &default_home(&host())).unwrap();
    assert_eq!(login.label, "main");
    assert!(login.is_default());
  }

  #[test]
  fn an_option_names_its_listed_login_and_an_unlisted_one_fails() {
    let cfg = config_with(vec![AntigravityAccount {
      label: "second".into(),
      config_dir: "/synthetic/gemini-two".into(),
    }]);
    let option = option_with_account("agy", Some("second"));
    let login = option_login(&cfg, &option, &default_home(&host())).unwrap();
    assert_eq!(login.label, "second");
    assert_eq!(login.gemini_dir, PathBuf::from("/synthetic/gemini-two"));
    assert!(!login.is_default());

    let stray = option_with_account("agy-stray", Some("nobody"));
    let error = option_login(&cfg, &stray, &default_home(&host())).unwrap_err().to_string();
    assert!(error.contains("agy-stray") && error.contains("accounts.antigravity"), "{error}");
  }

  #[test]
  fn the_config_check_refuses_an_account_the_list_lacks() {
    let mut cfg = synthetic_config(HOME);
    cfg.backends.options = vec![option_with_account("agy", Some("nobody"))];
    let error = check_option_accounts(&cfg).unwrap_err();
    assert!(error.contains("agy") && error.contains("accounts.antigravity"), "{error}");

    cfg.accounts.antigravity =
      vec![AntigravityAccount { label: "nobody".into(), config_dir: "/synthetic/gemini".into() }];
    assert!(check_option_accounts(&cfg).is_ok());
    // An option of another type's account key is not this check's business.
    cfg.backends.options[0].backend_type = "codex".into();
    cfg.accounts.antigravity.clear();
    assert!(check_option_accounts(&cfg).is_ok());
  }
}
