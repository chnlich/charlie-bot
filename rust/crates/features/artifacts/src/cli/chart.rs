//! The `artifact chart` verb: read a rows file and write the switchable figure's HTML fragment.

use std::fs;
use std::path::PathBuf;

use charliebot_cli_common::exit::CliExit;
use clap::{ArgAction, Args};

use crate::chart_html::{self, Request};
use crate::chart_stats::{self, Spec};

#[derive(Args)]
pub(super) struct ChartArgs {
  /// CSV file with a header line
  rows: PathBuf,
  /// Numeric column to draw, as COLUMN[=LABEL]; repeat for a value selector
  #[arg(long, required = true, action = ArgAction::Append)]
  value: Vec<String>,
  /// Grouping, as COLUMN[+COLUMN...][=LABEL]; repeat for more
  #[arg(long, action = ArgAction::Append)]
  by: Vec<String>,
  /// Which data the figure counts; the figure shows it
  #[arg(long, value_parser = not_blank)]
  population: String,
  /// Column with the number of samples behind each row, for a file with one row per group
  #[arg(long)]
  count: Option<String>,
  /// HTML fragment to write
  #[arg(long)]
  output: PathBuf,
}

fn not_blank(text: &str) -> Result<String, String> {
  if text.trim().is_empty() { Err("must not be blank".to_owned()) } else { Ok(text.to_owned()) }
}

/// Writes the fragment and returns the stdout line. A refusal writes nothing.
pub(super) fn run(args: &ChartArgs) -> Result<String, CliExit> {
  let shown = args.rows.display();
  let source = fs::read_to_string(&args.rows)
    .map_err(|error| CliExit::error(format!("could not read {shown}: {error}")))?;
  let file_name = args
    .rows
    .file_name()
    .ok_or_else(|| CliExit::error(format!("{shown} names no file")))?
    .to_string_lossy();
  let values = args.value.iter().map(|argument| Spec::value(argument)).collect::<Vec<_>>();
  let groupings = args.by.iter().map(|argument| Spec::grouping(argument)).collect::<Vec<_>>();
  let rows = chart_stats::read_rows(&source, &values, &groupings, args.count.as_deref())
    .map_err(|error| CliExit::error(format!("{shown}: {error:#}")))?;
  let fragment = chart_html::fragment(&Request {
    rows: &rows,
    values: &values,
    groupings: &groupings,
    population: &args.population,
    file_name: &file_name,
    source: &source,
  });
  let output = args.output.display();
  fs::write(&args.output, fragment)
    .map_err(|error| CliExit::error(format!("could not write {output}: {error}")))?;
  Ok(format!("wrote {output}\n"))
}
