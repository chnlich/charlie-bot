use charliebot_cli_common::args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_store::Store;
use clap::{Parser, Subcommand};
use std::ffi::OsString;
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
}

pub fn main(argv: &[OsString]) -> Result<(), CliExit> {
  let State { action: Action::Check } = args::parse("charliebot state", argv);
  let home = charliebot_home_or_exit()?;
  let registry = Arc::new(charliebot_wiring::hooks().map_err(CliExit::error_chain)?);
  let config = registry.load_config(&home).map_err(CliExit::error_chain)?;
  let store = Store::new(config, registry.metadata_slots(), registry.store_hooks())
    .map_err(CliExit::error_chain)?;
  if !store.check_state().map_err(|e| CliExit::usage(format!("{e:#}")))? {
    std::process::exit(1);
  }
  Ok(())
}
