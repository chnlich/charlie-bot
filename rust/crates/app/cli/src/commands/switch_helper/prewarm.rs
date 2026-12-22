//! The fact-checkpoint prewarm of a release switch. The switch runs it with the target release's binary while the old
//! server still serves, so the new server's boot finds each session's checkpoint at the current version.
//!
//! `prewarm-checkpoints HOME` opens HOME's store, builds the missing checkpoints ([`Store::prewarm_fact_checkpoints`])
//! and prints the counts as one line. It exits 1 when a session failed; the cause of each failure is a warn line on the
//! same output, which the switch logs. A home with no sessions prints zeros.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::logging;
use charliebot_store::Store;

use super::common::exact;

/// `prewarm-checkpoints HOME`: the prewarm. See the module comment for its output and exit code.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  // This process has no other subscriber, so the store's warn lines reach the output through the line layer.
  logging::init();
  let [home] = exact::<1>(args)?;
  let registry =
    charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let config =
    registry.load_config(Path::new(&home)).map_err(|error| CliExit::error(format!("{error:#}")))?;
  let registry = Arc::new(registry);
  let store = Store::new(config, registry.metadata_slots(), registry.store_hooks())
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let counts = store
    .prewarm_fact_checkpoints(|| false)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  println!(
    "built {} already built {} skipped {} failed {}",
    counts.built, counts.already_built, counts.skipped, counts.failed
  );
  if counts.failed > 0 {
    return Err(CliExit::error(format!(
      "{} session(s) failed to prewarm; the warn lines above name each cause",
      counts.failed
    )));
  }
  Ok(())
}
