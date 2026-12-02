//! The delegate command's adapter for the origin-reading-entry preflight.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;

/// Load the host's configured entries and apply the preflight to one task spec.
pub(super) fn check_task_spec(task_spec: &str, home: &Path) -> Result<(), CliExit> {
  let registry = charliebot_packages::registry().map_err(|error| CliExit::error(error.to_string()))?;
  let cfg = registry.load_config(home).map_err(|error| CliExit::error(error.to_string()))?;
  charliebot_tasks::delegate_origin::check_origin_reading_push_ban(task_spec, &cfg).map_err(CliExit::usage)
}
