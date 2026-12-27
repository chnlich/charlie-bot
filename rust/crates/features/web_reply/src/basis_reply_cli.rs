//! The `web reply` command's configured text-basis preflight.

use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE};
use charliebot_core::home;

use crate::basis_reply;

/// Refuses the reply before submission when it fails a configured basis check.
pub(crate) fn check(text: &str) -> Result<(), CliExit> {
  let home = home::charliebot_home_dir().map_err(|error| CliExit::error(error.to_string()))?;
  let findings = basis_reply::reply_findings(&home, text)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  if findings.is_empty() {
    return Ok(());
  }
  for finding in findings {
    println!("FAIL: {finding}");
  }
  println!("Basis hold: nothing was posted.");
  std::process::exit(HELD_EXIT_CODE);
}
