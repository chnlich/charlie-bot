//! The detail that tells one failure of a failing test from another, as a landing compares failures across commits.
//!
//! A failing testcase carries its panic message. The detail is the message's first line with each source location and
//! each `line N` removed: a location moves with any edit above it. The lines after the first carry run-specific values
//! (process ids, temporary paths, timestamps), so they are left out. The module-cycle check reports one block per
//! cycle, and each block names its package and modules, so each cycle is a failure of its own.

use std::sync::LazyLock;

use regex::Regex;

/// The start of a module-cycle block in the panic message of the structure check.
const CYCLE_BLOCK: &str = "module cycle in ";

/// A source location after a word: `:line` or `:line:col`, which the detail drops.
static LOCATION: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"(\S):\d+(?::\d+)?").expect("the location pattern compiles"));
/// A `line N` phrase, whose number the detail drops.
static LINE_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bline \d+\b").expect("the line pattern compiles"));

/// The details of one testcase's failure: one per cycle block, or the first message line. `text` is the body of the
/// `failure` or `error` element; `message` is its attribute, which stands in when the body is empty.
pub(crate) fn failure_details(text: &str, message: &str) -> Vec<String> {
  let body = if text.trim().is_empty() { message } else { text };
  let lines: Vec<&str> = body.lines().map(str::trim).collect();
  let cycles: Vec<String> =
    lines.iter().filter(|line| line.starts_with(CYCLE_BLOCK)).map(|line| normalize(line)).collect();
  if !cycles.is_empty() {
    return cycles;
  }
  let first = lines.iter().find(|line| !line.is_empty() && !is_panic_header(line)).map(|line| normalize(line));
  vec![first.unwrap_or_default()]
}

/// Whether a line opens a panic report, `thread '<test>' (<pid>) panicked at <location>:`, which names the process.
fn is_panic_header(line: &str) -> bool {
  line.starts_with("thread '") && line.contains(" panicked at ")
}

/// The line with its locations and line numbers removed, and its words joined by single spaces.
fn normalize(line: &str) -> String {
  let without_locations = LOCATION.replace_all(line, "$1");
  let without_lines = LINE_NUMBER.replace_all(&without_locations, "line");
  without_lines.split_whitespace().collect::<Vec<_>>().join(" ")
}
