//! The `disk-sweep` verb: `list` prints every candidate the scheduled `disk_sweep` handler would consider, with its
//! verdict. It runs the same scan and checks as the handler, under the same run deadline, and removes nothing.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::home::release_logs_dir;
use charliebot_core::proc_identity::PROC_ROOT;
use charliebot_core::release_start;
use charliebot_disk_sweep::config::{self, DiskSweepConfig};
use charliebot_disk_sweep::release_retention::{
  RetentionRequest, apply_for_release, select_for_release,
};
use charliebot_disk_sweep::standing::deadline::{Deadline, SystemClock};
use charliebot_disk_sweep::standing::records::PathResult;
use charliebot_disk_sweep::standing::{host_services, list_lines};
use charliebot_disk_sweep::sweep::{SweepMode, SweepRoots, run_sweep};
use charliebot_disk_sweep::{UnreadableProcesses, withheld_lines};
use chrono::Utc;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use tokio::runtime::Builder;

#[derive(Parser)]
#[command(name = "disk-sweep", about = "Inspect disk sweep candidates or clean aged release logs")]
struct DiskSweepCli {
  #[command(subcommand)]
  verb: DiskSweepVerb,
}

#[derive(Subcommand)]
enum DiskSweepVerb {
  /// Print every worktree candidate as a TSV row (class, path, freed_bytes, action, reason), then a total line, then
  /// the standing classes: one `class` line per class that ran (name, candidate count, bytes, age line), then one row
  /// per candidate (class, path, bytes, candidate, age line), then one row per candidate a live process holds (class,
  /// path, bytes, in-use, age line), then one `kept` row per path a guard keeps (class, path, guard `resume` or
  /// `reference`, kept, the record file that names the path). On stderr: the ids of the processes the guard cannot read,
  /// then one `withheld` row per same-uid process the kernel withholds, with its pid, command name and errno.
  List,
  /// Select release log candidates through the standing `release_logs` class. With `--apply`, write the candidate
  /// rows before removing them, then print each removal result. On stderr: the ids of the processes the guard cannot
  /// read, then one `withheld` row per same-uid process the kernel withholds; these do not fail the run.
  ReleaseLogs {
    #[arg(long)]
    apply: bool,
  },
}

/// Parse the arguments and run one verb. Parser errors print and exit on their own: help exits 0, a usage error
/// exits 2.
pub fn main(args: &[OsString], lazy_host: &LazyHost) -> Result<(), CliExit> {
  let command = with_infer_long_args(DiskSweepCli::command());
  let argv = std::iter::once(OsString::from("charliebot disk-sweep")).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli =
    DiskSweepCli::from_arg_matches(&matches).expect("try_get_matches_from validated the arguments");
  match cli.verb {
    DiskSweepVerb::List => list(lazy_host),
    DiskSweepVerb::ReleaseLogs { apply } => release_logs(lazy_host, apply),
  }
}

fn list(lazy_host: &LazyHost) -> Result<(), CliExit> {
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let roots = SweepRoots::from_config(&host.cfg);
  let deadline = Deadline::start(Arc::new(SystemClock), roots.disk_sweep.run_deadline_seconds);
  // `List` never calls the remover; the registry supplies it because the sweep's signature takes one.
  let remove_worktree =
    host.registry.worktree_remover().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let session_remove = host.registry.session_path_remover();
  let runtime = Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let report = runtime
    .block_on(run_sweep(
      roots,
      SweepMode::List,
      Utc::now(),
      deadline,
      remove_worktree,
      session_remove,
    ))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  if let Some(reason) = &report.stopped {
    return Err(CliExit::error(format!("disk-sweep list stopped: {reason}")));
  }
  print!("{}", report.list_lines());
  report_unreadable("list", &report.unreadable);
  Ok(())
}

/// Writes the processes a run could not read to stderr: their ids, then one `withheld` row per same-uid process the
/// kernel withheld. Stdout keeps only the verb's rows.
fn report_unreadable(verb: &str, unreadable: &UnreadableProcesses) {
  if !unreadable.is_empty() {
    let ids: Vec<String> = unreadable.keys().map(u32::to_string).collect();
    eprintln!("disk-sweep {verb}: unreadable process ids: {}", ids.join(", "));
  }
  for line in withheld_lines(unreadable) {
    eprintln!("disk-sweep {verb}: {line}");
  }
}

fn release_logs(lazy_host: &LazyHost, should_apply: bool) -> Result<(), CliExit> {
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let sweep_config = host.cfg.section::<DiskSweepConfig>(config::NAME);
  let protected = sweep_config
    .protected
    .clone()
    .ok_or_else(|| CliExit::error("disk_sweep.protected is missing"))?;
  let log_root = match std::env::var_os("CHARLIEBOT_RELEASE_LOG_DIR") {
    Some(path) if !path.is_empty() => PathBuf::from(path),
    Some(_) => return Err(CliExit::error("CHARLIEBOT_RELEASE_LOG_DIR is empty")),
    None => release_logs_dir(&host.cfg.charliebot_home),
  };
  let proc_root = PathBuf::from(PROC_ROOT);
  let request = RetentionRequest {
    log_root,
    releases_dir: release_start::releases_dir(),
    home: host.cfg.charliebot_home.clone(),
    services: host_services(),
    protected,
    now: Utc::now(),
    proc_root: &proc_root,
  };
  let selection = select_for_release(&request)
    .map_err(|error| CliExit::error(format!("disk-sweep release-logs: {error:#}")))?;
  let mut stdout = io::stdout().lock();
  for line in list_lines(&selection.classes) {
    writeln!(stdout, "{line}")
      .map_err(|error| CliExit::error(format!("writing release log candidates: {error}")))?;
  }
  stdout
    .flush()
    .map_err(|error| CliExit::error(format!("flushing release log candidates: {error}")))?;
  if !should_apply {
    report_unreadable("release-logs", &selection.unreadable);
    return Ok(());
  }
  let outcome = match apply_for_release(&selection.classes, &request) {
    Ok(outcome) => outcome,
    Err(error) => {
      report_unreadable("release-logs", &selection.unreadable);
      return Err(CliExit::error(format!("disk-sweep release-logs: {error:#}")));
    }
  };
  let mut unreadable = selection.unreadable;
  unreadable.extend(outcome.unreadable);
  report_unreadable("release-logs", &unreadable);
  if let Some(reason) = outcome.stopped {
    return Err(CliExit::error(format!("disk-sweep release-logs stopped: {reason}")));
  }
  let mut failed = Vec::new();
  for item in outcome.outcomes {
    writeln!(stdout, "result\t{}\t{:?}", item.path.display(), item.result)
      .map_err(|error| CliExit::error(format!("writing release log results: {error}")))?;
    if matches!(item.result, PathResult::Failed(_)) {
      failed.push(item.path.display().to_string());
    }
  }
  stdout
    .flush()
    .map_err(|error| CliExit::error(format!("flushing release log results: {error}")))?;
  if !failed.is_empty() {
    return Err(CliExit::error(format!(
      "disk-sweep release-logs failed to remove: {}",
      failed.join(", ")
    )));
  }
  Ok(())
}
