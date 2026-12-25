//! The `taste` CLI verbs: add, mark, query, index and candidates.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::config;
use clap::{Args, Parser, Subcommand};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

use crate::candidates::{self, CandidateSource};
use crate::store::{self, MarkStatus, Row, Store};

#[derive(Parser)]
#[command(
  name = "taste",
  about = "The user's choice precedents: add, mark, query, index and candidates"
)]
struct TasteCli {
  #[command(subcommand)]
  command: TasteCommand,
}

#[derive(Subcommand)]
enum TasteCommand {
  /// Validate a row file, assign its id, and append it.
  Add(AddArgs),
  /// Cover a row with a memory entry or retract it.
  Mark(MarkArgs),
  /// Print a domain's active rows, then one line per covered row.
  Query(QueryArgs),
  /// Print the segment that every manager and worker run receives.
  Index,
  /// Print the choice candidates that the extractor reads.
  Candidates(CandidatesArgs),
}

#[derive(Args)]
struct AddArgs {
  /// The row's JSON file.
  #[arg(long)]
  file: PathBuf,
}

#[derive(Args)]
struct MarkArgs {
  /// The row id to mark.
  id: String,
  /// The memory entry that now covers the row.
  #[arg(long)]
  covered_by: Option<String>,
  /// Withdraw a row whose source the extractor read wrong.
  #[arg(long)]
  retracted: bool,
  /// Why the row is withdrawn. Required with --retracted.
  #[arg(long)]
  reason: Option<String>,
}

#[derive(Args)]
struct QueryArgs {
  /// The domain to print, such as work/code-review.
  #[arg(long)]
  domain: String,
  /// Print the rows that were active at this RFC 3339 moment instead of today's active rows.
  #[arg(long)]
  as_of: Option<String>,
  /// Print each row as one JSON object per line.
  #[arg(long)]
  json: bool,
}

#[derive(Args)]
struct CandidatesArgs {
  /// Only candidates at or after this RFC 3339 moment.
  #[arg(long)]
  since: String,
  /// Comma-separated sources: comments, notes, downvote-replies, chat.
  #[arg(long)]
  sources: Option<String>,
}

/// Parse the taste arguments and run one verb. `read_plans` reads one session's plan registry. Only `candidates`
/// calls it.
pub fn main<F>(args: &[OsString], read_plans: F) -> Result<(), CliExit>
where
  F: Fn(&Path) -> anyhow::Result<Option<Vec<Value>>>,
{
  let cli: TasteCli = cli_args::parse("charliebot taste", args);
  match cli.command {
    TasteCommand::Add(args) => add(&args),
    TasteCommand::Mark(args) => mark(&args),
    TasteCommand::Query(args) => query(&args),
    TasteCommand::Index => index(),
    TasteCommand::Candidates(args) => candidates(&args, &read_plans),
  }
}

fn store_dir() -> Result<PathBuf, CliExit> {
  let home_dir = charliebot_home_or_exit()?;
  Ok(store::taste_dir(&home_dir))
}

fn add(args: &AddArgs) -> Result<(), CliExit> {
  let text = std::fs::read_to_string(&args.file)
    .map_err(|error| CliExit::error(format!("{}: {error}", args.file.display())))?;
  let value: Value = serde_json::from_str(&text)
    .map_err(|error| CliExit::error(format!("{}: invalid JSON: {error}", args.file.display())))?;
  let id =
    store::add_row(&store_dir()?, &value).map_err(|error| CliExit::error(format!("{error:#}")))?;
  println!("{id}");
  Ok(())
}

fn mark(args: &MarkArgs) -> Result<(), CliExit> {
  let status = match (&args.covered_by, args.retracted, &args.reason) {
    (Some(entry), false, None) if !entry.trim().is_empty() => MarkStatus::Covered(entry.clone()),
    (Some(_), false, Some(_)) => {
      return Err(CliExit::error("--reason belongs to --retracted, not --covered-by"));
    }
    (Some(_), true, _) => {
      return Err(CliExit::error("give exactly one of --covered-by or --retracted"));
    }
    (None, true, Some(reason)) if !reason.trim().is_empty() => {
      MarkStatus::Retracted(reason.clone())
    }
    (None, true, _) => return Err(CliExit::error("--retracted needs --reason")),
    (None, false, _) => {
      return Err(CliExit::error("give exactly one of --covered-by or --retracted"));
    }
    (Some(_), false, None) => return Err(CliExit::error("--covered-by needs a non-empty entry")),
  };
  store::add_mark(&store_dir()?, &args.id, status)
    .map_err(|error| CliExit::error(format!("{error:#}")))
}

fn query(args: &QueryArgs) -> Result<(), CliExit> {
  let store =
    store::load_store(&store_dir()?).map_err(|error| CliExit::error(format!("{error:#}")))?;
  for line in query_lines(&store, args)? {
    println!("{line}");
  }
  Ok(())
}

/// The lines `taste query` prints. Only the plain text view of today's rows lists covered rows: `--json` and
/// `--as-of` callers read whole rows.
fn query_lines(store: &Store, args: &QueryArgs) -> Result<Vec<String>, CliExit> {
  let mut covered = Vec::new();
  let rows = match &args.as_of {
    Some(moment) => {
      let moment = parse_moment(moment, "--as-of")?;
      store.rows_as_of(&args.domain, moment)
    }
    None if args.json => store.query_domain(&args.domain).map_err(CliExit::error)?,
    None => {
      let (active, covered_rows) =
        store.query_domain_with_covered(&args.domain).map_err(CliExit::error)?;
      covered = covered_rows;
      active
    }
  };
  let mut lines = Vec::new();
  for row in rows {
    if args.json {
      lines.push(
        serde_json::to_string(&store::row_value(row))
          .map_err(|error| CliExit::error(error.to_string()))?,
      );
    } else {
      lines.push(compact_row(row));
    }
  }
  for (row, entry) in covered {
    lines.push(covered_line(row, &entry)?);
  }
  Ok(lines)
}

fn index() -> Result<(), CliExit> {
  let text = store::load_store(&store_dir()?)
    .map_err(|error| CliExit::error(format!("{error:#}")))?
    .index_text();
  // Exactly the injected segment: no trailing newline the contribution does not carry.
  print!("{text}");
  Ok(())
}

fn candidates<F>(args: &CandidatesArgs, read_plans: &F) -> Result<(), CliExit>
where
  F: Fn(&Path) -> anyhow::Result<Option<Vec<Value>>>,
{
  let since = parse_moment(&args.since, "--since")?;
  let sources = match &args.sources {
    None => CandidateSource::all(),
    Some(list) => {
      let mut sources = BTreeSet::new();
      for value in list.split(',') {
        let source = CandidateSource::parse(value)
          .map_err(|detail| CliExit::error(format!("--sources: {detail}")))?;
        sources.insert(source);
      }
      sources
    }
  };
  let home_dir = charliebot_home_or_exit()?;
  let sessions_root = config::sessions_dir_in(&home_dir);
  let candidates = candidates::collect(&sessions_root, since, &sources, read_plans)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  for candidate in candidates {
    println!(
      "{}",
      serde_json::to_string(&candidate.to_value())
        .map_err(|error| CliExit::error(error.to_string()))?
    );
  }
  Ok(())
}

fn parse_moment(value: &str, flag: &str) -> Result<OffsetDateTime, CliExit> {
  OffsetDateTime::parse(value, &Rfc3339)
    .map_err(|error| CliExit::error(format!("{flag}: not an RFC 3339 timestamp: {error}")))
}

/// One row's compact line: id, date, situation, options, chosen, reason and link.
fn compact_row(row: &Row) -> String {
  let options = if row.options.is_empty() { "(none)".to_string() } else { row.options.join(" | ") };
  format!(
    "{} · {} · situation: {} · options: {} · chosen: {} · reason: {} · link: {}",
    row.id, row.decided_at, row.situation, options, row.chosen, row.reason, row.source.url
  )
}

/// A covered row's short line: id, UTC decision date, chosen and the covering entry.
fn covered_line(row: &Row, entry: &str) -> Result<String, CliExit> {
  let decided = parse_moment(&row.decided_at, "decided_at")?.to_offset(UtcOffset::UTC).date();
  Ok(format!("{} · {decided} · chosen: {} · covered_by: {entry}", row.id, row.chosen))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn text_query_adds_covered_lines_without_retracted_or_superseded_rows() {
    let dir = tempfile::tempdir().expect("the test directory is created");
    let add = |number: u32, supersedes: Option<&str>| {
      let row = json!({
        "decided_at": "2026-12-09T20:00:00-08:00",
        "domain": "work/code-review",
        "kind": "choice",
        "situation": "a plan fork",
        "chosen": format!("choice {number}"),
        "reason": "未说明",
        "source": {"session_id": "s", "url": "/?session=s", "event_id": format!("e{number}")},
        "supersedes": supersedes,
      });
      store::add_row(dir.path(), &row).expect("the row is added")
    };
    let mark = |id: &str, status| store::add_mark(dir.path(), id, status).expect("the mark lands");
    let cover = || MarkStatus::Covered("memory:a/b".to_string());
    add(1, None);
    add(2, None);
    mark("T2", cover());
    add(3, None);
    mark("T3", MarkStatus::Retracted("misread".to_string()));
    add(4, None);
    mark("T4", cover());
    add(5, Some("T4"));

    let lines = |json: bool, domain: &str| {
      let args = QueryArgs { domain: domain.to_string(), as_of: None, json };
      query_lines(&store::load_store(dir.path()).expect("the store loads"), &args)
    };
    let covered = "T2 · 2026-12-10 · chosen: choice 2 · covered_by: memory:a/b";
    let text = lines(false, "work/code-review").expect("the domain is known");
    assert_eq!(text.len(), 3, "{text:?}");
    assert!(text[0].starts_with("T1 · ") && text[1].starts_with("T5 · "), "{text:?}");
    assert_eq!(text[2], covered);
    assert_eq!(lines(true, "work/code-review").expect("the domain is known").len(), 2);
    assert!(lines(false, "life/food").is_err());

    mark("T1", cover());
    mark("T5", cover());
    assert_eq!(lines(false, "work/code-review").expect("covered rows keep it known").len(), 3);
    assert!(lines(true, "work/code-review").is_err());
  }
}
