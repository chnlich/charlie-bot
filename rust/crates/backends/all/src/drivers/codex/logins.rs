//! The Codex logins of a host: the default home `~/.codex`, labeled `main`, and the `accounts.codex` entries. Every
//! reader and launch takes a login's home from here, so one login's rollouts never stand for another's.

use std::path::{Path, PathBuf};

use charliebot_core::accounts::ACCOUNT_KEY;
use charliebot_core::backend_types;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::usage::DEFAULT_ACCOUNT_LABEL;

use super::options;

/// One Codex login: its label and its `CODEX_HOME`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Login {
  pub label: String,
  pub home: PathBuf,
}

impl Login {
  /// Whether this is the default login, which a run reaches without a `CODEX_HOME` of its own.
  pub fn is_default(&self) -> bool {
    self.label == DEFAULT_ACCOUNT_LABEL
  }
}

/// The default login first, then each `accounts.codex` entry in config order.
pub fn all(cfg: &CharlieBotConfig, default_home: &Path) -> Vec<Login> {
  let mut logins =
    vec![Login { label: DEFAULT_ACCOUNT_LABEL.to_string(), home: default_home.to_path_buf() }];
  logins.extend(cfg.accounts.codex.iter().map(|account| Login {
    label: account.label.clone(),
    home: PathBuf::from(&account.config_dir),
  }));
  logins
}

/// The login `option` runs on: the `accounts.codex` entry its `account` names, else the default login. A label the
/// list lacks fails.
pub fn option_login(
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  default_home: &Path,
) -> anyhow::Result<Login> {
  if let Some(account) = cfg.codex_option_account(option) {
    return Ok(Login { label: account.label.clone(), home: PathBuf::from(&account.config_dir) });
  }
  if let Some(label) = option.type_fields.get(ACCOUNT_KEY).filter(|label| !label.is_null()) {
    anyhow::bail!(
      "backend {:?} names account {label:?}, which accounts.codex does not list",
      option.id
    );
  }
  Ok(Login { label: DEFAULT_ACCOUNT_LABEL.to_string(), home: default_home.to_path_buf() })
}

/// The config check that every `account` of a `codex` option names a login of `accounts.codex`. The error names the
/// option id and the label.
pub fn check_option_accounts(cfg: &CharlieBotConfig) -> Result<(), String> {
  let codex_options =
    cfg.backends.options.iter().filter(|option| option.backend_type == backend_types::CODEX);
  for option in codex_options {
    let Some(label) = options::parse(&option.type_fields)?.account else { continue };
    if cfg.codex_option_account(option).is_none() {
      return Err(format!(
        "backends.options: backend {:?} names account {label:?}, which accounts.codex does not list",
        option.id
      ));
    }
  }
  Ok(())
}
