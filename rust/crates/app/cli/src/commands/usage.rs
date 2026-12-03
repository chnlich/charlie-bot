//! `charliebot usage`: captures token usage and rebuilds native run records in a ledger.

use std::ffi::OsString;
use std::path::PathBuf;

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::json_out;
use charliebot_usage_page::{UsageLedger, capture_local, default_ledger_path, host_name, rebuild_run_records};
use clap::{Parser, Subcommand};
use serde_json::json;

#[derive(Parser)]
#[command(name = "usage", about = "Maintain the token usage ledger")]
struct UsageCli {
  #[command(subcommand)]
  verb: UsageVerb,
}

#[derive(Subcommand)]
enum UsageVerb {
  /// Capture this host's usage logs and print the number of records read per source
  Capture {
    /// The ledger to capture into; defaults to the profile home's usage/ledger.sqlite3
    #[arg(long)]
    ledger: Option<PathBuf>,
  },
  /// Recompute this host's native run records from their raw logs and print the count rebuilt
  RebuildRuns {
    /// The ledger to rebuild; defaults to the profile home's usage/ledger.sqlite3
    #[arg(long)]
    ledger: Option<PathBuf>,
  },
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: UsageCli = cli_args::parse("charliebot usage", args);
  let registry = charliebot_packages::registry().map_err(|error| CliExit::error(error.to_string()))?;
  let home = charliebot_home_or_exit()?;
  let cfg = registry.load_config(&home).map_err(|error| CliExit::error(error.to_string()))?;
  let path = match &cli.verb {
    UsageVerb::Capture { ledger } | UsageVerb::RebuildRuns { ledger } => {
      ledger.clone().unwrap_or_else(|| default_ledger_path(&cfg.charliebot_home))
    }
  };
  if !path.is_file() {
    return Err(CliExit::error(format!("no ledger at {}", path.display())));
  }
  let host = host_name().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let mut ledger = UsageLedger::open(path.clone()).map_err(|error| CliExit::error(format!("{error:#}")))?;
  let result = match cli.verb {
    UsageVerb::Capture { .. } => {
      let captured =
        capture_local(&mut ledger, &cfg, &registry).map_err(|error| CliExit::error(format!("{error:#}")))?;
      json!({"ledger": path.display().to_string(), "host": host, "captured": captured})
    }
    UsageVerb::RebuildRuns { .. } => {
      let rebuilt = rebuild_run_records(&mut ledger, &host, &cfg, &registry)
        .map_err(|error| CliExit::error(format!("{error:#}")))?;
      json!({"ledger": path.display().to_string(), "host": host, "rebuilt": rebuilt})
    }
  };
  ledger.close().map_err(|error| CliExit::error(format!("{error:#}")))?;
  json_out::print_result(&result);
  Ok(())
}
