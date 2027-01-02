//! The `session-files` verb: `list` shows what the next move would take, `restore` brings moved files back.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_cron::session_files::{Plan, plan_list, restore};
use chrono::Utc;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

#[derive(Parser)]
#[command(
  name = "session-files",
  about = "List and restore the files that the daily session-file move takes"
)]
struct SessionFilesCli {
  #[command(subcommand)]
  verb: Verb,
}

#[derive(Subcommand)]
enum Verb {
  /// Print what the next run would move, read-only, as TSV (session, bytes, path), then totals
  ///
  /// Needs the `session_files` config section. Moves, writes and contacts nothing. Each line is one file; the last
  /// line is `total`, sessions, files, bytes. With `--kept`, the rows are the files that stay in those sessions and a
  /// fourth column names the reason, followed by one `kept` total per reason. A session that cannot be read is an
  /// `unread` line.
  List {
    /// Print the files that stay, with the reason, instead of the files that would move
    #[arg(long)]
    kept: bool,
  },
  /// Bring a session's moved files back to their places
  ///
  /// Each file comes from the newest copy that holds it. An existing file is never written over: one that differs is
  /// named and left, and the command fails. A copy ends `session_files.days_copy_stays` days after its move. While the
  /// session stays closed, a later run moves the restored files again; reopen its task to keep them.
  Restore {
    /// The session id
    #[arg(long)]
    session: String,
    /// A file or folder relative to the session directory; restore only that
    #[arg(long)]
    path: Option<PathBuf>,
  },
}

pub fn main(args: &[OsString], lazy_host: &LazyHost) -> Result<(), CliExit> {
  let command = with_infer_long_args(SessionFilesCli::command());
  let argv =
    std::iter::once(OsString::from("charliebot session-files")).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli = SessionFilesCli::from_arg_matches(&matches)
    .expect("try_get_matches_from validated the arguments");
  let cfg = &lazy_host.get().map_err(CliExit::error_chain)?.cfg;
  match cli.verb {
    Verb::List { kept } => {
      let plan = plan_list(cfg, Utc::now()).map_err(CliExit::error_chain)?;
      print!("{}", render(&plan, kept));
    }
    Verb::Restore { session, path } => {
      println!("{}", restore(cfg, &session, path.as_deref()).map_err(CliExit::error_chain)?);
    }
  }
  Ok(())
}

fn render(plan: &Plan, kept: bool) -> String {
  let clean = |text: String| text.replace(['\t', '\r', '\n'], " ");
  let mut lines = Vec::new();
  let mut reasons: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
  let (mut sessions, mut files, mut bytes) = (0, 0, 0u64);
  for session in &plan.sessions {
    sessions += usize::from(!session.files.is_empty());
    files += session.files.len();
    bytes += session.files.iter().map(|file| file.size).sum::<u64>();
    if kept {
      for file in &session.kept {
        let total = reasons.entry(file.reason.as_str()).or_default();
        total.0 += 1;
        total.1 += file.size;
        let path = clean(session.dir.join(&file.rel).display().to_string());
        lines.push(format!("{}\t{}\t{path}\t{}", session.id, file.size, file.reason.as_str()));
      }
    } else {
      for file in &session.files {
        let path = clean(session.dir.join(&file.rel).display().to_string());
        lines.push(format!("{}\t{}\t{path}", session.id, file.size));
      }
    }
  }
  lines.extend(
    plan.unread.iter().map(|(id, error)| format!("unread\t{id}\t{}", clean(error.clone()))),
  );
  lines.extend(
    reasons.iter().map(|(reason, (count, size))| format!("kept\t{reason}\t{count}\t{size}")),
  );
  lines.push(format!("total\t{sessions}\t{files}\t{bytes}"));
  lines.join("\n") + "\n"
}
