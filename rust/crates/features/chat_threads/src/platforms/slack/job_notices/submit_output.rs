//! The job keys that a submit command's output prints, read from one raw output line of a run.

use std::sync::LazyLock;

use memchr::memmem::Finder;
use regex::bytes::Regex;

/// The fixed text of each printed form: a line with neither is never matched against [`SUBMIT`].
static MARKS: LazyLock<[Finder; 2]> =
  LazyLock::new(|| [Finder::new("Run ID: "), Finder::new(" is in your queue")]);
/// A key is `<cluster>-<id>`, so it holds a `-`.
static SUBMIT: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(concat!(
    r"Run ID: ([0-9A-Za-z_]+(?:-[0-9A-Za-z_]+)+)",
    r"|run ([0-9A-Za-z_]+(?:-[0-9A-Za-z_]+)+) is in your queue"
  ))
  .expect("the submit pattern is valid")
});

pub(super) fn job_keys(line: &[u8]) -> Vec<String> {
  if MARKS.iter().all(|mark| mark.find(line).is_none()) {
    return Vec::new();
  }
  SUBMIT
    .captures_iter(line)
    .filter_map(|found| found.get(1).or_else(|| found.get(2)))
    .map(|key| String::from_utf8_lossy(key.as_bytes()).into_owned())
    .collect()
}

/// Whether the printed `key` is a submit of the job `named`: the same key, or one that goes on after a `-`. So the
/// submit of job 123 is not one of job 12.
pub(super) fn names(key: &str, named: &str) -> bool {
  key.strip_prefix(named).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}
