//! The Slurm job ids a burst names. The program reads them from the burst's text, so the model
//! never supplies one.

use std::sync::LazyLock;

use regex::Regex;

/// The most job ids one burst looks up. Each id costs one ssh run per configured host.
pub const MAX_JOB_IDS: usize = 3;

/// A word that is a job id, and the full stop that may end it. A letter or a digit after the full
/// stop makes the word a decimal, a version or a file name.
static JOB_ID_WORD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^([0-9]{5,10}(?:_[0-9]{1,7})?)(?:\.(?:[^0-9A-Za-z].*)?)?$").expect("a fixed pattern")
});

/// The job ids of `text`, in order of appearance and without repeats. A digit run is an id when it
/// has 5 to 10 digits and no character joins it to a word, a path, a link, a reference or a decimal
/// number. An array task id `<id>_<n>` with 1 to 7 digits in `<n>` is one id, its task number
/// included. A full stop after the run ends a sentence and joins nothing unless a letter or a digit
/// follows it.
pub fn job_ids(text: &str) -> Vec<String> {
  let joins = |c: char| c.is_ascii_alphanumeric() || "._-/#@%+=".contains(c);
  let mut ids: Vec<String> = Vec::new();
  for found in text.split(|c| !joins(c)).filter_map(|word| JOB_ID_WORD.captures(word)) {
    let id = found[1].to_string();
    if !ids.contains(&id) {
      ids.push(id);
    }
  }
  ids
}

#[cfg(test)]
mod tests {
  use super::job_ids;

  #[test]
  fn a_job_or_array_task_id_is_read_once_in_order() {
    for (text, ids) in [
      ("job 1234567 failed", vec!["1234567"]),
      ("is it 1234567.", vec!["1234567"]),
      ("1234567 and 7654321 and 1234567", vec!["1234567", "7654321"]),
      ("作业1234567的日志，作业 7654321。", vec!["1234567", "7654321"]),
      ("1234567_17, and 1234567 too", vec!["1234567_17", "1234567"]),
      ("is it 1234567_17.", vec!["1234567_17"]),
    ] {
      assert_eq!(job_ids(text), ids, "{text}");
    }
  }

  #[test]
  fn numbers_that_are_not_job_ids_are_not_read() {
    for text in [
      "1234",
      "12345678901",
      "1765800100.000100",
      "v1.2345678",
      "https://example.test/jobs/1234567",
      "#1234567",
      "abc1234567",
      "1234567abc",
      "user_1234567",
      "x-1234567",
      "100%1234567",
      "1234567_",
      "1_17",
      "1234567_12345678",
    ] {
      assert!(job_ids(text).is_empty(), "{text}");
    }
  }
}
