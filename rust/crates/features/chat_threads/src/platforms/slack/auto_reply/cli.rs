//! `charliebot slack auto-reply`: the verbs of the auto-reply. Each verb reads Slack and GitHub and writes only its own
//! output file; none sends to Slack.

use std::path::PathBuf;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::logging;
use clap::{Args, Subcommand};
use tokio::runtime::Builder;

use super::backfill::{self, BackfillSummary};

#[derive(Args)]
pub struct AutoReplyCommand {
  #[command(subcommand)]
  verb: AutoReplyVerb,
}

#[derive(Subcommand)]
enum AutoReplyVerb {
  /// Write one JSON line per burst sent to the operator in a date range, with the auto-reply decision for it
  Backfill(BackfillArgs),
}

#[derive(Args)]
struct BackfillArgs {
  /// The first day, YYYY-MM-DD, in the configured timezone
  #[arg(long)]
  from: String,
  /// The last day, YYYY-MM-DD, included
  #[arg(long)]
  to: String,
  /// The JSON Lines file. Created with mode 0600; a run adds only the bursts the file does not hold yet
  #[arg(long, value_name = "PATH")]
  output: PathBuf,
}

/// Runs one auto-reply verb on the composed host.
pub fn auto_reply(args: &AutoReplyCommand, host: &LazyHost) -> Result<(), CliExit> {
  let host = host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let runtime = Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(format!("start the runtime: {error}")))?;
  match &args.verb {
    AutoReplyVerb::Backfill(backfill_args) => {
      // The decision's refusal and malformed-answer events go to stdout, so a run's log names the rule that held a reply.
      logging::init();
      let summary = runtime
        .block_on(backfill::run(
          host,
          &backfill_args.from,
          &backfill_args.to,
          &backfill_args.output,
        ))
        .map_err(|error| CliExit::error(format!("{error:#}")))?;
      println!("{summary}");
      exit_of(&summary)
    }
  }
}

/// The exit of a backfill that has written every burst: 1 when one or more bursts failed and their error lines are in
/// the output, 0 otherwise.
pub fn exit_of(summary: &BackfillSummary) -> Result<(), CliExit> {
  if summary.errors == 0 {
    return Ok(());
  }
  Err(CliExit::error(format!(
    "{} burst(s) failed; their error lines are in the output and a rerun tries them again",
    summary.errors
  )))
}
