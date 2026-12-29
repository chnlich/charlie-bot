//! The entry that the run-bound write boundaries share: it finds the run that the hook event belongs to.

use std::env::VarError;
use std::path::Path;

use charliebot_core::home::{CHARLIEBOT_HOME_ENV, explicit_charliebot_home};
use charliebot_core::run_token::RUN_TOKEN_ENV;
use serde_json::Value;

/// A run-bound write boundary's verdict on a hook event: `check` judges the event for the run whose token the
/// environment holds. `boundary` names the boundary when `CHARLIEBOT_HOME` is missing.
pub(super) fn refusal(
  event: &Value,
  boundary: &str,
  check: impl FnOnce(&Value, &Path, &str) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
  // The unit tests call the dispatch in-process, where a managed run's token would bound every synthetic event; each
  // boundary's own tests call its `check` directly. The shipped hook and integration tests always take the env path.
  if cfg!(test) {
    return Ok(None);
  }
  let token = match std::env::var(RUN_TOKEN_ENV) {
    Ok(token) => token,
    Err(VarError::NotPresent) => return Ok(None),
    Err(error) => return Err(format!("{RUN_TOKEN_ENV} is not valid text: {error}")),
  };
  let home = explicit_charliebot_home().map_err(|error| error.to_string())?.ok_or_else(|| {
    format!("{CHARLIEBOT_HOME_ENV} is not set, so the {boundary} boundary cannot find its run")
  })?;
  check(event, &home, &token)
}
