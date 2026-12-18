//! The Devin logins that the `devin` options run under. A login is one Devin CLI data directory: the host's own login, or
//! the `data_home` of an option. Each login keeps its own status reading and free models, so a quota bucket names one login.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use charliebot_agents::cli_base::CliHost;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::usage::DEFAULT_ACCOUNT_LABEL;

use crate::drivers::devin::options;
use crate::drivers::devin::quota_state::DevinQuotaState;

/// The backend type name of the options that run under these logins.
const TYPE: &str = "devin";

/// One Devin login: its label in quota buckets and the panel, its data directory, its credentials file and its quota state.
pub struct DevinLogin {
  label: String,
  data_home: Option<PathBuf>,
  credentials_path: PathBuf,
  state: DevinQuotaState,
}

/// The label of the login under `data_home`: the host's own login is `main`, and any other login
/// takes its directory's final name.
fn login_label(data_home: Option<&Path>) -> anyhow::Result<String> {
  match data_home {
    None => Ok(DEFAULT_ACCOUNT_LABEL.to_string()),
    Some(dir) => {
      dir.file_name().and_then(|name| name.to_str()).map(str::to_string).with_context(|| {
        format!(
          "the devin data_home {} has no final directory name to label its login",
          dir.display()
        )
      })
    }
  }
}

impl DevinLogin {
  /// The host's own login, or the login under `data_home`, labelled as [`login_label`] names it.
  fn new(host: &CliHost, data_home: Option<PathBuf>) -> anyhow::Result<Self> {
    let label = login_label(data_home.as_deref())?;
    let credentials_path = match &data_home {
      None => host.home.join(".local/share/devin/credentials.toml"),
      Some(dir) => dir.join("devin/credentials.toml"),
    };
    Ok(Self { label, data_home, credentials_path, state: DevinQuotaState::default() })
  }

  pub fn label(&self) -> &str {
    &self.label
  }

  pub fn data_home(&self) -> Option<&Path> {
    self.data_home.as_deref()
  }

  pub fn credentials_path(&self) -> &Path {
    &self.credentials_path
  }

  pub fn state(&self) -> &DevinQuotaState {
    &self.state
  }
}

/// The registry of the Devin logins, keyed by `data_home`. A login is created at its first use.
pub struct DevinLogins {
  host: CliHost,
  logins: Mutex<BTreeMap<Option<PathBuf>, Arc<DevinLogin>>>,
}

impl DevinLogins {
  pub fn new(host: CliHost) -> Self {
    Self { host, logins: Mutex::new(BTreeMap::new()) }
  }

  pub fn host(&self) -> &CliHost {
    &self.host
  }

  /// The login that `option` runs under.
  pub fn login_of(&self, option: &BackendOption) -> anyhow::Result<Arc<DevinLogin>> {
    self.login(options::data_home(option)?)
  }

  /// The login under `data_home`, created at its first use. [`check_login_labels`] refuses a config
  /// whose logins would share a label, so each registered login has its own quota account.
  pub fn login(&self, data_home: Option<PathBuf>) -> anyhow::Result<Arc<DevinLogin>> {
    let mut logins = self.logins.lock().expect("the Devin login registry is not poisoned");
    if let Some(login) = logins.get(&data_home) {
      return Ok(Arc::clone(login));
    }
    let login = Arc::new(DevinLogin::new(&self.host, data_home.clone())?);
    logins.insert(data_home, Arc::clone(&login));
    Ok(login)
  }

  /// The logins that the devin options of `cfg` run under, each once, in config order.
  pub fn logins_of(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<DevinLogin>>> {
    let mut logins: Vec<Arc<DevinLogin>> = Vec::new();
    for option in cfg.backends.options.iter().filter(|option| option.backend_type == TYPE) {
      let login = self.login_of(option)?;
      if !logins.iter().any(|known| Arc::ptr_eq(known, &login)) {
        logins.push(login);
      }
    }
    Ok(logins)
  }
}

/// The config check that gives each login its own label. A label names one quota account, so two
/// data homes that end in one directory name, or a data home named `main` beside an option on the
/// host login, fail the load. Options that name one data home share its login.
pub fn check_login_labels(cfg: &CharlieBotConfig) -> Result<(), String> {
  let mut owners: BTreeMap<String, Option<PathBuf>> = BTreeMap::new();
  for option in cfg.backends.options.iter().filter(|option| option.backend_type == TYPE) {
    let data_home = options::data_home(option).map_err(|error| refusal(option, error))?;
    let label = login_label(data_home.as_deref()).map_err(|error| refusal(option, error))?;
    if let Some(owner) = owners.get(&label)
      && owner != &data_home
    {
      return Err(format!(
        "backends.options: backend {:?} names {}, and another devin option names {}; \
         both would be labelled {label:?}, so rename one login directory",
        option.id,
        describe(data_home.as_deref()),
        describe(owner.as_deref()),
      ));
    }
    owners.insert(label, data_home);
  }
  Ok(())
}

/// The refusal of `option`'s config entry, naming the error its label could not be formed from.
fn refusal(option: &BackendOption, error: anyhow::Error) -> String {
  format!("backends.options: backend {:?}: {error:#}", option.id)
}

/// A login as a refusal names it: the host's own login, or the `data_home` of an option.
fn describe(data_home: Option<&Path>) -> String {
  match data_home {
    None => "the host login".to_string(),
    Some(dir) => format!("data_home {}", dir.display()),
  }
}
