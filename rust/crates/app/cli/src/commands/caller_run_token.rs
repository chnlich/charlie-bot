//! The calling run's credential as the land verbs read it from their environment.
//!
//! `land` and `land queue` both read `CHARLIEBOT_RUN_TOKEN` before they act, so the reader sits in this leaf module
//! that both use; `land` already reaches `land_queue` for its subcommands, and a shared reader in either would make a
//! module cycle.

use std::env::VarError;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::run_token::RUN_TOKEN_ENV;

/// The calling run's token from the run environment. The server sets it in every agent run; a shell outside a run has
/// none.
pub(super) fn caller_run_token() -> Result<Option<String>, CliExit> {
  match std::env::var(RUN_TOKEN_ENV) {
    Ok(token) => Ok(Some(token)),
    Err(VarError::NotPresent) => Ok(None),
    Err(error) => Err(CliExit::error(format!("{RUN_TOKEN_ENV} is not valid text: {error}"))),
  }
}
