use charliebot_cli_common::args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::home_fence;
use charliebot_store::{StateCopyOutcome, Store};
use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

#[derive(Parser)]
struct State {
  #[command(subcommand)]
  action: Action,
}

#[derive(Subcommand)]
enum Action {
  /// Compare all sessions and runs. For large homes use charliebot scan-run -- charliebot state check.
  Check,
  /// Write every file copy the state database still owes into its session file.
  Copy,
}

pub fn main(argv: &[OsString]) -> Result<(), CliExit> {
  let State { action } = args::parse("charliebot state", argv);
  let home = charliebot_home_or_exit()?;
  let registry = Arc::new(charliebot_wiring::hooks().map_err(CliExit::error_chain)?);
  let config = registry.load_config(&home).map_err(CliExit::error_chain)?;
  let store = Store::new(config, registry.metadata_slots(), registry.store_hooks())
    .map_err(CliExit::error_chain)?;
  match action {
    Action::Check => {
      if !store.check_state().map_err(|e| CliExit::usage(format!("{e:#}")))? {
        std::process::exit(1);
      }
    }
    Action::Copy => copy(&store, &home)?,
  }
  Ok(())
}

/// `state copy`: a home whose database is missing, below the owed-copies version, or holding no due mark
/// changes nothing; otherwise the home's writer fence is held while the copies land — a server holding it
/// refuses the command — and a copy that cannot be written fails it after the rest are done.
fn copy(store: &Store, home: &Path) -> Result<(), CliExit> {
  if !store.state_copy_applies().map_err(CliExit::error_chain)?
    || !store.state_copies_owed().map_err(CliExit::error_chain)?
  {
    return finish_copy(&StateCopyOutcome::default());
  }
  let _fence = home_fence::acquire_home_writer_fence(home, "state copy")
    .map_err(|error| CliExit::error(error.to_string()))?;
  let outcome = store.copy_state_files().map_err(CliExit::error_chain)?;
  finish_copy(&outcome)
}

/// The pass's lines, then its count line; a failed copy exits 1 once every other copy had its chance.
fn finish_copy(outcome: &StateCopyOutcome) -> Result<(), CliExit> {
  for line in &outcome.lines {
    println!("{line}");
  }
  println!("copied={} kept_files={}", outcome.copied, outcome.kept_files);
  if outcome.failed > 0 {
    std::process::exit(1);
  }
  Ok(())
}
