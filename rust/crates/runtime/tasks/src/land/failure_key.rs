//! The detail of a failing test, the failure's identity, and the failures that one job's reports name.
//!
//! A failing testcase carries its panic message. The detail is the message's first line with its real values: the panic
//! header is left out, since it names the process. Two failures of one test are the same failure when their details have
//! one key (`key_of`). The key drops each source location and each `line N` phrase, since a location moves with any edit
//! above it. It replaces the text that differs between runs of one failure with a placeholder: a temporary path's random
//! name, a duration, a process id and a port. It replaces each other number, an integer, a decimal, a hexadecimal value or
//! a number inside a longer word, with one placeholder, so a count or an id that differs between runs is not a new
//! failure. The lines after the first carry run-specific values too, so they are left out. The module-cycle check reports
//! one block per cycle, and each block names its package and modules, so each cycle is a failure of its own.

use std::cmp::Ordering;
use std::collections::BTreeSet;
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
static LINE_NUMBER: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\bline \d+\b").expect("the line pattern compiles"));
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
  .map(|(pattern, placeholder)| {
    (Regex::new(pattern).expect("the volatile pattern compiles"), placeholder)
  })
  .collect()
});
/// A number that the key replaces with `NUMBER`: a hexadecimal value with its `0x` prefix, or a decimal with an optional
/// fraction. A number inside a longer word matches too, so `run-42` keys as `run-<n>`.
static NUMBER_VALUE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"0[xX][0-9a-fA-F]+|\d+(?:\.\d+)?").expect("the number pattern compiles")
});

/// A terminal escape sequence, such as a color code.
static ANSI: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("the escape pattern compiles"));
/// The runner's timestamp that starts a job log line.
static LOG_TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\x{feff}?\d{4}-\d\d-\d\dT[\d:.]+Z ").expect("the timestamp pattern compiles")
});

/// The line the runner writes when a step's script exits with a failure. It is the same for every failure.
const EXIT_LINE: &str = "##[error]Process completed with exit code";
/// The first words of cargo's progress lines, which differ with the cache of each run.
const CARGO_PROGRESS: [&str; 9] = [
  "Adding",
  "Blocking",
  "Checking",
  "Compiling",
  "Downloaded",
  "Downloading",
  "Finished",
  "Locking",
  "Updating",
];

/// The failure keys of a job log: its `error:` and `error[<code>]` lines, each as its code and the key of its message
/// (`key_of`). A log with no such line is keyed by what its failed step printed (`step_lines`).
pub(crate) fn error_lines(log: &str) -> BTreeSet<String> {
  let lines: Vec<String> = log
    .lines()
    .map(|line| {
      let plain = ANSI.replace_all(line, "");
      words(&LOG_TIMESTAMP.replace(&plain, ""))
    })
    .collect();
  let named: BTreeSet<String> = lines
    .iter()
    .filter_map(|text| {
      if !(text.starts_with("error:") || text.starts_with("error[")) {
        return None;
      }
      let (code, message) = text.split_once(':')?;
      // Cargo's closing line counts the errors, which differs when a head fixes one of them.
      let message = match message.split_once(" due to ") {
        Some((head, _)) if message.contains("could not compile") => head,
        _ => message,
      };
      Some(format!("{code}:{}", key_of(message)))
    })
    .collect();
  if named.is_empty() { step_lines(&lines) } else { named }
}

/// The keys of a failed step that prints no `error:` line: the `##[error]` annotations, and the files that
/// `cargo fmt --check` names in its `Diff in` lines. Without such a file, the lines that the failed script printed,
/// which run from the end of its command group to the exit line.
fn step_lines(lines: &[String]) -> BTreeSet<String> {
  let annotations =
    lines.iter().filter(|line| line.starts_with("##[error]") && !line.starts_with(EXIT_LINE));
  let mut found: Vec<&String> = lines.iter().filter(|line| line.starts_with("Diff in ")).collect();
  if found.is_empty()
    && let Some(end) = lines.iter().position(|line| line.starts_with(EXIT_LINE))
    && let Some(group) = lines[..end].iter().rposition(|line| line == "##[endgroup]")
  {
    found = lines[group + 1..end]
      .iter()
      .filter(|line| {
        let first = line.split(' ').next().unwrap_or_default();
        !line.is_empty()
          && !line.starts_with("##[")
          && !line.starts_with("Running `")
          && !CARGO_PROGRESS.contains(&first)
      })
      .collect();
  }
  found.into_iter().chain(annotations).map(|line| key_of(line)).collect()
}

/// The details of one testcase's failure: one per cycle block, or the first message line. `text` is the body of the
/// `failure` or `error` element; `message` is its attribute, which stands in when the body is empty.
pub(crate) fn failure_details(text: &str, message: &str) -> Vec<String> {
  let body = if text.trim().is_empty() { message } else { text };
  let lines: Vec<&str> = body.lines().map(str::trim).collect();
  let cycles: Vec<String> =
    lines.iter().filter(|line| line.starts_with(CYCLE_BLOCK)).map(|line| words(line)).collect();
  if !cycles.is_empty() {
    return cycles;
  }
  let first =
    lines.iter().find(|line| !line.is_empty() && !is_panic_header(line)).map(|line| words(line));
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

/// One failure of one test: its binary id, its name and its detail, the message the failure reports. Two failures are
/// equal when they name the same binary and test and their details have one key (`key_of`), so a failure that differs
/// from another only in its numbers is the same failure.
#[derive(Clone, Debug)]
pub(crate) struct TestId {
  pub(crate) binary: String,
  pub(crate) name: String,
  pub(crate) detail: String,
}

impl TestId {
  /// What a landing compares: the binary, the name and the key of the detail.
  fn identity(&self) -> (&str, &str, String) {
    (&self.binary, &self.name, key_of(&self.detail))
  }
}

impl PartialEq for TestId {
  fn eq(&self, other: &Self) -> bool {
    self.identity() == other.identity()
  }
}

impl Eq for TestId {}

impl PartialOrd for TestId {
  fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
    Some(self.cmp(other))
  }
}

impl Ord for TestId {
  fn cmp(&self, other: &Self) -> Ordering {
    self.identity().cmp(&other.identity())
  }
}

/// What one job's reports say about its failures: the failing tests they name, or the time limit of a step that cut a
/// report off, which names no test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum JobFailures {
  /// The failing tests of the job's reports, in document order.
  Tests(Vec<TestId>),
  /// A report that a step's time limit cut off: the note names the step and its limit.
  CutOff(String),
}

impl JobFailures {
  /// The failing tests the job's reports name; `None` when a time limit cut a report off, so the tests are unknown.
  pub(crate) fn named_tests(self) -> Option<Vec<TestId>> {
    match self {
      Self::Tests(found) => Some(found),
      Self::CutOff(_) => None,
    }
  }

  /// The note of the time limit that cut a report off, when one did.
  pub(crate) fn cut_off(&self) -> Option<&str> {
    match self {
      Self::Tests(_) => None,
      Self::CutOff(note) => Some(note.as_str()),
    }
  }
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
    let head =
      "assertion failed: /tmp/charliebot-junit-4821-998877 took 12ms in pid 4821 on port 40123";
    let main =
      "assertion failed: /tmp/charliebot-junit-1177-554433 took 9 s in pid 1177 on port 51002";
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
