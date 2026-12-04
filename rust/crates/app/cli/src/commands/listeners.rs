//! The `listeners` command: the forms of the one-time thread-to-listener conversion that run outside the server.
//!
//! `restore-conversion --backup <file>` puts the three old watermark values of each session back from a conversion backup.
//! It is the rollback step for a release that still reads watermarks, and it writes through the store, so run it with the
//! server stopped. `count-conversion --home <dir>` prints how many sessions a conversion would convert against a profile
//! home, counted from the home's metadata files; it writes nothing, so it runs against the live home before a switch.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_agents::cli_host::LazyHost;
use charliebot_chat_threads::listener::convert;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_registry::store_hooks::store_hooks;
use charliebot_store::Store;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
  name = "listeners",
  about = "Restore a session-listener conversion backup, or count the sessions it would convert"
)]
struct ListenersCli {
  #[command(subcommand)]
  command: ListenersCommand,
}

#[derive(Subcommand)]
enum ListenersCommand {
  /// Put the watermark values of a conversion backup back on their sessions. Run it with the server stopped.
  RestoreConversion {
    /// The backup file the conversion wrote, `listeners/conversion-backup.json` under the profile home
    #[arg(long)]
    backup: PathBuf,
  },
  /// Print how many sessions the conversion would convert against a profile home. Writes nothing.
  CountConversion {
    /// The profile home to count
    #[arg(long)]
    home: PathBuf,
  },
}

/// Parse the arguments and run the form they name. Parser errors print and exit on their own.
pub fn main(args: &[OsString], lazy_host: &LazyHost) -> Result<(), CliExit> {
  let cli: ListenersCli = cli_args::parse("charliebot listeners", args);
  match cli.command {
    ListenersCommand::RestoreConversion { backup } => restore(&backup, lazy_host),
    ListenersCommand::CountConversion { home } => count(&home),
  }
}

fn restore(backup: &Path, lazy_host: &LazyHost) -> Result<(), CliExit> {
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let store = Store::new(host.cfg.clone(), host.registry.metadata_slots(), store_hooks(Arc::clone(&host.registry)))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let platforms = convert::platform_list(&host.registry);
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let restored = runtime
    .block_on(convert::restore(&store, &platforms, backup))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  println!("restored {restored} sessions from {}", backup.display());
  Ok(())
}

fn count(home: &Path) -> Result<(), CliExit> {
  let registry = charliebot_packages::registry().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let platforms = convert::platform_list(&registry);
  let sessions = convert::count_in_home(home, &platforms).map_err(|error| CliExit::error(format!("{error:#}")))?;
  println!("{sessions}");
  Ok(())
}
