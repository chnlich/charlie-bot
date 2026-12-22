//! The host's workspace directories, which the memory CLI reads when a proposal commit names a workspace repository.

use std::path::PathBuf;

use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};

/// The `paths.workspace_dirs` of the profile's `config.yaml`, loaded with the registered packages' schema, so the
/// memory CLI reads the list the server reads. The memory CLI calls it only when a commit needs it.
pub fn workspace_dirs() -> Result<Vec<PathBuf>, CliExit> {
  let home = charliebot_home_or_exit()?;
  let registry =
    charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let config = registry.load_config(&home).map_err(|error| CliExit::error(format!("{error:#}")))?;
  Ok(config.paths.workspace_dirs.iter().map(PathBuf::from).collect())
}
