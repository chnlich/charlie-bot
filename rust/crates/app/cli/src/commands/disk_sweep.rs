//! The `disk-sweep` verb: `list` prints every candidate the scheduled `disk_sweep` handler would consider, with its
//! verdict. It runs the same scan and checks as the handler, under the same run deadline, and removes nothing.

use std::ffi::OsString;
use std::sync::Arc;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_disk_sweep::standing::deadline::{Deadline, SystemClock};
use charliebot_disk_sweep::sweep::{SweepMode, SweepRoots, run_sweep};
use charliebot_disk_sweep::{UnreadableProcesses, withheld_lines};
use chrono::Utc;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use tokio::runtime::Builder;

#[derive(Parser)]
#[command(name = "disk-sweep", about = "Inspect disk sweep candidates")]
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
