//! `charliebot usage`: captures token usage, rebuilds the per-call run records, restores or backfills them in a ledger.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::json_out;
use charliebot_usage_page::run_split::{backfill_cache_write_1h, mark_keep_whole, restore_runs};
use charliebot_usage_page::waste_scan::{
  ScanOptions, ScanOutput, parse_daily_alert_usd, scan_window,
};
use charliebot_usage_page::{
  UsageLedger, capture_local, default_ledger_path, host_name, rebuild_run_records,
};
use clap::{Parser, Subcommand};
use serde_json::{Map, Value, json};

use super::scan_run;

#[derive(Parser)]
#[command(name = "usage", about = "Maintain the token usage ledger")]
struct UsageCli {
  #[command(subcommand)]
  verb: UsageVerb,
}

#[derive(Subcommand)]
enum UsageVerb {
  /// Scan recent usage for token waste patterns and rework guardrails
  Scan {
    /// Number of full calendar days in the instance zone to scan
    #[arg(long, default_value_t = 7)]
    days: u32,
    /// Directory for the JSON snapshot and Markdown summary
    #[arg(long)]
    out: Option<PathBuf>,
    /// Prior scan JSON snapshot for rate and guardrail comparison
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Flag each day whose Gemini list cost is above this many USD; absent, no day is flagged
    #[arg(long = "gemini-daily-alert-usd", value_name = "USD", value_parser = parse_daily_alert_usd)]
    gemini_daily_alert_usd: Option<f64>,
  },
  #[command(flatten)]
  Ledger(LedgerVerb),
}

#[derive(Subcommand)]
enum LedgerVerb {
  /// Capture this host's usage logs and print the number of records read per source
  Capture {
    /// The ledger to capture into; defaults to the profile home's usage/ledger.sqlite3
    #[arg(long)]
    ledger: Option<PathBuf>,
    /// A run to keep whole, as one `run:` row instead of per-call rows; repeatable
    #[arg(long = "keep-whole", value_name = "RUN_ID")]
    keep_whole: Vec<String>,
  },
  /// Rebuild this host's run records from their raw logs: Claude Code runs split into per-call rows, each replaced row
  /// backed up. Prints the runs split, the runs kept whole by `--keep-whole` and the runs with no API call, and the
  /// backups held.
  RebuildRuns {
    /// The ledger to rebuild; defaults to the profile home's usage/ledger.sqlite3
    #[arg(long)]
    ledger: Option<PathBuf>,
    /// A run to keep whole, as one `run:` row instead of per-call rows; repeatable
    #[arg(long = "keep-whole", value_name = "RUN_ID")]
    keep_whole: Vec<String>,
  },
  /// Restore every run row the rebuild replaced from its backup, removing its per-call rows
  RestoreRuns {
    /// The ledger to restore; defaults to the profile home's usage/ledger.sqlite3
    #[arg(long)]
    ledger: Option<PathBuf>,
  },
  /// Fill missing model call counts from whole-run logs
  BackfillCalls {
    #[arg(long)]
    ledger: Option<PathBuf>,
  },
  /// Fill the 1-hour cache-write split of Claude transcript rows from their transcripts
  #[command(name = "backfill-1h")]
  Backfill1h {
    /// The ledger to fill; defaults to the profile home's usage/ledger.sqlite3
    #[arg(long)]
    ledger: Option<PathBuf>,
  },
}

fn run_scan(home: &Path, options: ScanOptions) -> Result<(), CliExit> {
  // The scan walks the session store, so it takes its turn with the other heavy scans.
  let _lock = scan_run::acquire(home, "charliebot usage scan")?;
  let output = scan_window(home, &options).map_err(CliExit::error_chain)?;
  match output {
    ScanOutput::Markdown(markdown) => print!("{markdown}"),
    ScanOutput::Pointer(pointer) => json_out::print_result(&pointer),
  }
  Ok(())
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: UsageCli = cli_args::parse("charliebot usage", args);
  let registry = charliebot_wiring::hooks().map_err(|error| CliExit::error(error.to_string()))?;
  let home = charliebot_home_or_exit()?;
  let cfg = registry.load_config(&home).map_err(|error| CliExit::error(error.to_string()))?;
  charliebot_core::instance_zone::install(&cfg.timezone);
  let verb = match cli.verb {
    UsageVerb::Scan { days, out, baseline, gemini_daily_alert_usd } => {
      let options = ScanOptions { days, out, baseline, gemini_daily_alert_usd };
      return run_scan(&cfg.charliebot_home, options);
    }
    UsageVerb::Ledger(verb) => verb,
  };
  let path = match &verb {
    LedgerVerb::Capture { ledger, .. }
    | LedgerVerb::RebuildRuns { ledger, .. }
    | LedgerVerb::RestoreRuns { ledger }
    | LedgerVerb::BackfillCalls { ledger }
    | LedgerVerb::Backfill1h { ledger } => {
      ledger.clone().unwrap_or_else(|| default_ledger_path(&cfg.charliebot_home))
    }
  };
  if !path.is_file() {
    return Err(CliExit::error(format!("no ledger at {}", path.display())));
  }
  let host = host_name().map_err(CliExit::error_chain)?;
  let mut ledger = UsageLedger::open(path.clone()).map_err(CliExit::error_chain)?;
  let result = match verb {
    LedgerVerb::Capture { keep_whole, .. } => {
      mark_keep_whole(&ledger, &keep_whole).map_err(CliExit::error_chain)?;
      let captured = capture_local(&mut ledger, &cfg, &registry).map_err(CliExit::error_chain)?;
      json!({"ledger": path.display().to_string(), "host": host, "captured": captured})
    }
    LedgerVerb::RebuildRuns { keep_whole, .. } => {
      let rebuilt = rebuild_run_records(&mut ledger, &host, &cfg, &registry, &keep_whole)
        .map_err(CliExit::error_chain)?;
      json!({
        "ledger": path.display().to_string(),
        "host": host,
        "rewritten": rebuilt.rewritten,
        "split": rebuilt.split.split.len(),
        "kept_whole": rebuilt.split.kept_whole,
        "zero_calls": rebuilt.split.zero_calls,
        "backups": rebuilt.split.backups,
      })
    }
    LedgerVerb::RestoreRuns { .. } => {
      let restored = restore_runs(&ledger).map_err(CliExit::error_chain)?;
      json!({"ledger": path.display().to_string(), "restored": restored})
    }
    LedgerVerb::BackfillCalls { .. } => {
      let accounts = charliebot_usage_page::capture::backfill_calls(&ledger, &cfg, &registry)
        .map_err(CliExit::error_chain)?;
      json!({"accounts": accounts})
    }
    LedgerVerb::Backfill1h { .. } => {
      let report = backfill_cache_write_1h(&ledger, &registry).map_err(CliExit::error_chain)?;
      let unknown: Map<String, Value> =
        report.unknown_by_model.into_iter().map(|(model, rows)| (model, json!(rows))).collect();
      json!({
        "ledger": path.display().to_string(),
        "updated": report.updated,
        "missing_transcripts": report.missing_transcripts,
        "marked_unknown": report.marked_unknown,
        "unknown_by_model": unknown,
      })
    }
  };
  ledger.close().map_err(CliExit::error_chain)?;
  json_out::print_result(&result);
  Ok(())
}
