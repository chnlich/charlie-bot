//! The detail of a failing test, and the key that a landing compares failures by.
//!
//! A failing testcase carries its panic message. The detail is the message's first line with its real values: the panic
//! header is left out, since it names the process. Two failures of one test are the same failure when their details have
//! one key (`key_of`). The key drops each source location and each `line N` phrase, since a location moves with any edit
//! above it. It replaces the text that differs between runs of one failure with a placeholder: a temporary path's random
//! name, a duration, a process id and a port. It replaces each other number, an integer, a decimal, a hexadecimal value or
//! a number inside a longer word, with one placeholder, so a count or an id that differs between runs is not a new
//! failure. The lines after the first carry run-specific values too, so they are left out. The module-cycle check reports
//! one block per cycle, and each block names its package and modules, so each cycle is a failure of its own.

use std::sync::LazyLock;

use regex::Regex;

/// The start of a module-cycle block in the panic message of the structure check.
const CYCLE_BLOCK: &str = "module cycle in ";
/// The placeholder that replaces each number of a key.
const NUMBER: &str = "<n>";

/// A source location after a word: `:line` or `:line:col`, which the key drops.
static LOCATION: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"(\S):\d+(?::\d+)?").expect("the location pattern compiles"));
/// A `line N` phrase, whose number the key drops.
static LINE_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bline \d+\b").expect("the line pattern compiles"));
/// The text that differs between runs of one failure, each with the placeholder that replaces it: a path under the
/// temporary directory, a duration, a process id and a port.
static VOLATILE: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
  [
    (r"/tmp/\S+", "/tmp/<path>"),
    (r"\b\d+(?:\.\d+)?\s?(?:ms|µs|us|ns|s)\b", "<duration>"),
    (r"\bpid\W{0,2}\d+", "pid"),
    (r"\bport\W{0,2}\d+", "port"),
  ]
  .into_iter()
  .map(|(pattern, placeholder)| (Regex::new(pattern).expect("the volatile pattern compiles"), placeholder))
  .collect()
});
/// A number that the key replaces with `NUMBER`: a hexadecimal value with its `0x` prefix, or a decimal with an optional
/// fraction. A number inside a longer word matches too, so `run-42` keys as `run-<n>`.
static NUMBER_VALUE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"0[xX][0-9a-fA-F]+|\d+(?:\.\d+)?").expect("the number pattern compiles"));

/// The details of one testcase's failure: one per cycle block, or the first message line. `text` is the body of the
/// `failure` or `error` element; `message` is its attribute, which stands in when the body is empty.
pub(crate) fn failure_details(text: &str, message: &str) -> Vec<String> {
  let body = if text.trim().is_empty() { message } else { text };
  let lines: Vec<&str> = body.lines().map(str::trim).collect();
  let cycles: Vec<String> = lines.iter().filter(|line| line.starts_with(CYCLE_BLOCK)).map(|line| words(line)).collect();
  if !cycles.is_empty() {
    return cycles;
  }
  let first = lines.iter().find(|line| !line.is_empty() && !is_panic_header(line)).map(|line| words(line));
  vec![first.unwrap_or_default()]
}

/// Whether a line opens a panic report, `thread '<test>' (<pid>) panicked at <location>:`, which names the process.
fn is_panic_header(line: &str) -> bool {
  line.starts_with("thread '") && line.contains(" panicked at ")
}

/// The key of a detail: the detail without its locations and `line N` phrases, with its volatile text and each of its
/// numbers replaced by a placeholder. Two failures of one test are the same failure when their details have one key.
pub(crate) fn key_of(detail: &str) -> String {
  let without_locations = LOCATION.replace_all(detail, "$1");
  let mut text = LINE_NUMBER.replace_all(&without_locations, "line").into_owned();
  for (pattern, placeholder) in VOLATILE.iter() {
    text = pattern.replace_all(&text, *placeholder).into_owned();
  }
  NUMBER_VALUE.replace_all(&text, NUMBER).into_owned()
}

/// The line with its words joined by single spaces.
fn words(line: &str) -> String {
  line.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
  use super::{failure_details, key_of};

  /// The key of the detail of a one-line message.
  fn key(message: &str) -> String {
    key_of(&failure_details(message, "")[0])
  }

  #[test]
  fn a_failure_that_differs_only_in_its_temporary_path_duration_pid_or_port_has_one_key() {
    let head = "assertion failed: /tmp/charliebot-junit-4821-998877 took 12ms in pid 4821 on port 40123";
    let main = "assertion failed: /tmp/charliebot-junit-1177-554433 took 9 s in pid 1177 on port 51002";
    assert_eq!(key(head), key(main));
  }

  #[test]
  fn a_number_is_one_placeholder_in_the_key_and_the_detail_keeps_its_real_value() {
    let message = "served 10260 over the budget";
    assert_eq!(failure_details(message, ""), [message]);
    assert_eq!(key(message), key("served 10263 over the budget"));
    assert_eq!(key("ratio 1.25 at 0x7ffd4c3a1b20"), key("ratio 3.5 at 0x7ffe9d2c3b40"));
    assert_eq!(key("run-4821/shard-7 done"), key("run-77/shard-12 done"));
    assert_ne!(key(message), key("served 10260 under the budget"));
  }
}
