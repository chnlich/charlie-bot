//! The server log directory: where the launcher writes the server's logs, and where readers of them look.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The default server log directory, the launcher's `CHARLIEBOT_LOG_DIR` default.
pub const DEFAULT_LOG_DIR: &str = "/tmp/charliebot-logs";
/// The environment variable that moves the server log directory.
pub const LOG_DIR_ENV: &str = "CHARLIEBOT_LOG_DIR";

/// The server log directory: `CHARLIEBOT_LOG_DIR` when set, else [`DEFAULT_LOG_DIR`].
pub fn log_dir_from_environment(environment: &BTreeMap<String, String>) -> PathBuf {
  environment.get(LOG_DIR_ENV).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(DEFAULT_LOG_DIR))
}
