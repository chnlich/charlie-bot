//! The option fields of the `devin` type. `data_home` names the XDG data directory of the Devin login that an option runs
//! under. Without it, the option runs under the host's own login.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use charliebot_core::config::{BackendOption, OptionField, OptionFieldDefault};
use charliebot_core::paths;
use charliebot_services::backend::Env;
use charliebot_services::option_model::{
  UnknownOptionFieldStyle, optional_text, validate_field_names,
};
use serde_yaml::Mapping;

/// The backend type name in the wording of option errors.
const TYPE: &str = "devin";
/// The option field that names an option's Devin login directory.
pub const DATA_HOME_KEY: &str = "data_home";

pub const SCHEMA: &[OptionField] = &[OptionField::field(DATA_HOME_KEY, OptionFieldDefault::Null)];

/// The option model of the `devin` type: `data_home` is the only field, and it must be an absolute path.
pub fn option_model(fields: &Mapping) -> Result<(), String> {
  validate_field_names(fields, SCHEMA, TYPE, UnknownOptionFieldStyle::Unknown)?;
  if let Some(path) = optional_text(fields, TYPE, DATA_HOME_KEY)?
    && !Path::new(&path).is_absolute()
  {
    return Err(format!("devin option {DATA_HOME_KEY} must be an absolute path, got {path:?}"));
  }
  Ok(())
}

/// The login directory of `option`: its `data_home`, or `None` for the host's own login.
pub fn data_home(option: &BackendOption) -> anyhow::Result<Option<PathBuf>> {
  let text = optional_text(&option.type_fields, TYPE, DATA_HOME_KEY).map_err(anyhow::Error::msg)?;
  Ok(text.map(PathBuf::from))
}

/// The environment of a Devin process under `data_home`, where `XDG_DATA_HOME` names the directory. The host's own login
/// adds nothing, so its process keeps the environment it inherits.
pub fn login_env(data_home: Option<&Path>) -> Env {
  data_home
    .map(|dir| BTreeMap::from([(paths::XDG_DATA_HOME_ENV.to_string(), dir.display().to_string())]))
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
  use charliebot_core::config::PoolBilling;

  use super::*;
  use crate::shared::test_support::backend_option;

  /// A devin option whose type fields are `fields`, as the config loader stores them.
  fn option_with(fields: &str) -> BackendOption {
    let mut option = backend_option("dv", TYPE, "swe-2-test", Some(PoolBilling::Subscription));
    option.type_fields = serde_yaml::from_str(fields).unwrap();
    option
  }

  #[test]
  fn an_option_without_data_home_is_accepted_and_names_the_host_login() {
    assert!(option_model(&Mapping::new()).is_ok());
    assert_eq!(data_home(&option_with("{}")).unwrap(), None);
    assert!(login_env(None).is_empty());
  }

  #[test]
  fn an_absolute_data_home_is_accepted_and_names_its_login_directory() {
    let option = option_with("data_home: /synthetic/devin-login\n");
    assert!(option_model(&option.type_fields).is_ok());
    assert_eq!(data_home(&option).unwrap(), Some(PathBuf::from("/synthetic/devin-login")));
    assert_eq!(
      login_env(Some(Path::new("/synthetic/devin-login"))),
      BTreeMap::from([("XDG_DATA_HOME".to_string(), "/synthetic/devin-login".to_string())])
    );
  }

  #[test]
  fn a_relative_or_non_string_data_home_and_any_other_field_are_refused() {
    let relative: Mapping = serde_yaml::from_str("data_home: devin-login\n").unwrap();
    assert_eq!(
      option_model(&relative).unwrap_err(),
      "devin option data_home must be an absolute path, got \"devin-login\""
    );
    let number: Mapping = serde_yaml::from_str("data_home: 3\n").unwrap();
    assert_eq!(
      option_model(&number).unwrap_err(),
      "devin option data_home must be a string or null"
    );
    let extra: Mapping = serde_yaml::from_str("effort: high\n").unwrap();
    assert_eq!(option_model(&extra).unwrap_err(), "unknown devin option field \"effort\"");
  }
}
