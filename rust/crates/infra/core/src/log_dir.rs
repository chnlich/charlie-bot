//! The server log directory: where the launcher writes the server's logs, and where readers of them look.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::home::{self, HomeError};

/// The environment variable that moves the server log directory.
pub const LOG_DIR_ENV: &str = "CHARLIEBOT_LOG_DIR";

/// The stamp a server log's file name carries: the launcher writes each launch's log as `server_YYYYMMDD_HHMMSS.log`.
/// `None` for a file name that is no server log's.
pub fn server_log_stamp(file_name: &str) -> Option<&str> {
  file_name.strip_prefix("server_")?.strip_suffix(".log")
}

/// The server log directory: `CHARLIEBOT_LOG_DIR` when set and not blank, else the server logs under the profile home
/// that `CHARLIEBOT_HOME` names in `environment`, or under the default home when that variable is unset.
pub fn log_dir_from_environment(
  environment: &BTreeMap<String, String>,
) -> Result<PathBuf, HomeError> {
  if let Some(dir) = environment.get(LOG_DIR_ENV).filter(|dir| !dir.trim().is_empty()) {
    return Ok(PathBuf::from(dir));
  }
  let raw_home = environment.get(home::CHARLIEBOT_HOME_ENV).map_or("", String::as_str);
  let profile_home = home::resolve_home_with(raw_home, home::process_home_dir)?;
  Ok(home::server_logs_dir(&profile_home))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_default_directory_is_the_server_logs_under_the_profile_home() {
    let environment = BTreeMap::from([(
      home::CHARLIEBOT_HOME_ENV.to_string(),
      std::env::temp_dir().join("charliebot-log-dir").display().to_string(),
    )]);
    let dir = log_dir_from_environment(&environment).unwrap();
    assert!(dir.ends_with("charliebot-log-dir/logs/server"), "{}", dir.display());
  }

  #[test]
  fn the_log_dir_variable_moves_the_directory() {
    let environment = BTreeMap::from([(LOG_DIR_ENV.to_string(), "/srv/logs".to_string())]);
    assert_eq!(log_dir_from_environment(&environment).unwrap(), PathBuf::from("/srv/logs"));
  }
}
