//! The Slurm job ids a burst names. The program reads them from the burst's text, so the model
//! never supplies one.

/// The most job ids one burst looks up. Each id costs one ssh run per configured host.
pub const MAX_JOB_IDS: usize = 3;

const MIN_DIGITS: usize = 5;
const MAX_DIGITS: usize = 10;
const MAX_TASK_DIGITS: usize = 7;

/// The job ids of `text`, in order of appearance and without repeats. A digit run is an id when it
/// has 5 to 10 digits and no character joins it to a word, a path, a link, a reference or a decimal
/// number. An array task id `<id>_<n>` with 1 to 7 digits in `<n>` is one id, its task number
/// included. A full stop after the run ends a sentence and joins nothing unless a letter or a digit
/// follows it.
pub fn job_ids(text: &str) -> Vec<String> {
  let bytes = text.as_bytes();
  let mut ids: Vec<String> = Vec::new();
  let mut index = 0;
  while index < bytes.len() {
    if !bytes[index].is_ascii_digit() {
      index += 1;
      continue;
    }
    let start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
      index += 1;
    }
    let is_job =
      (MIN_DIGITS..=MAX_DIGITS).contains(&(index - start)) && !joined_before(bytes, start);
    let end = if is_job { array_end(bytes, index) } else { index };
    if is_job && !joined_after(bytes, end) {
      let id = text[start..end].to_string();
      if !ids.contains(&id) {
        ids.push(id);
      }
    }
    index = end;
  }
  ids
}

/// The end of the id whose job number ends at `job_end`: the task number after an underscore when
/// it has 1 to 7 digits, otherwise `job_end`. A task number of another length leaves the underscore
/// to join the job number to what follows.
fn array_end(bytes: &[u8], job_end: usize) -> usize {
  if bytes.get(job_end) != Some(&b'_') {
    return job_end;
  }
  let task_start = job_end + 1;
  let mut task_end = task_start;
  while task_end < bytes.len() && bytes[task_end].is_ascii_digit() {
    task_end += 1;
  }
  if (1..=MAX_TASK_DIGITS).contains(&(task_end - task_start)) { task_end } else { job_end }
}

/// Whether the byte before a digit run joins it: a joining character, or a full stop that makes a
/// decimal or a version.
fn joined_before(bytes: &[u8], start: usize) -> bool {
  start > 0 && (joins(bytes[start - 1]) || bytes[start - 1] == b'.')
}

/// Whether the byte after a digit run joins it: a joining character, or a full stop that a letter
/// or digit follows.
fn joined_after(bytes: &[u8], end: usize) -> bool {
  match bytes.get(end) {
    None => false,
    Some(b'.') => bytes.get(end + 1).is_some_and(u8::is_ascii_alphanumeric),
    Some(&byte) => joins(byte),
  }
}

/// The ASCII characters that join a run of digits to what they touch.
fn joins(byte: u8) -> bool {
  byte.is_ascii_alphanumeric()
    || matches!(byte, b'_' | b'-' | b'/' | b'#' | b'@' | b'%' | b'+' | b'=')
}

#[cfg(test)]
mod tests {
  use super::job_ids;

  #[test]
  fn a_bare_or_sentence_final_id_is_read_once_in_order() {
    assert_eq!(job_ids("job 1234567 failed"), vec!["1234567"]);
    assert_eq!(job_ids("is it 1234567."), vec!["1234567"]);
    assert_eq!(job_ids("1234567 and 7654321 and 1234567"), vec!["1234567", "7654321"]);
    assert_eq!(job_ids("作业1234567的日志，作业 7654321。"), vec!["1234567", "7654321"]);
  }

  #[test]
  fn an_array_task_id_is_one_id_with_its_task_number() {
    assert_eq!(job_ids("job 1234567_17 failed"), vec!["1234567_17"]);
    assert_eq!(job_ids("1234567_17, and 1234567 too"), vec!["1234567_17", "1234567"]);
    assert_eq!(job_ids("is it 1234567_17."), vec!["1234567_17"]);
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
