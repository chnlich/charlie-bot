//! Reads the answers of the job source's remote commands. Each parser fails on an answer it does
//! not recognise, and the source then gives no material from that answer. An error does not repeat
//! the answer's text, because a job name or a file name in it may be one that the job's owner chose.

use anyhow::{Context, Result, bail};
use charliebot_triggers::end_record::{sacct_end_remote_ns, sacct_probe_prefix};

use super::job_remote::{OPEN_REFUSED, TAIL_READ, TAIL_WITHHELD, checked_path};

/// One job's allocation-level row from sacct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobStatus {
  pub user: String,
  pub state: String,
  pub exit_code: String,
  pub start: String,
  pub end: String,
  pub elapsed: String,
  pub nodes: String,
  pub name: String,
  /// The end as an epoch in ns, on the remote clock. None while the job has not ended.
  pub ended_ns: Option<i128>,
}

/// What the status command printed for one host and job id.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StatusAnswer {
  /// None when the host does not know the job.
  pub status: Option<JobStatus>,
  pub stdout_path: Option<String>,
  pub stderr_path: Option<String>,
}

/// Reads the status answer for job `id`. After the two lines of the remote clock and zone come the
/// sacct rows, then the scontrol block, which starts at its first `JobId=` line.
///
/// The sacct answer must be one row or none. A job name that holds a newline gives more lines,
/// which is an error. The one exception is a job name whose second line starts with `JobId=`: that
/// line starts the scontrol block, so no extra sacct line is left. When scontrol still lists the
/// job, its own block makes a second block, which is an error. When scontrol no longer lists it,
/// the owner of the job can forge the status answer of that own job through such a name. The path
/// that block names still passes every access check, and the owner may name any path as the job's
/// log. This is accepted.
pub fn parse_status(stdout: &str, id: &str) -> Result<StatusAnswer> {
  let zone = sacct_probe_prefix(stdout).zone_seconds.context("the remote zone is unreadable")?;
  let lines: Vec<&str> = stdout.lines().skip(2).collect();
  let block_at = lines.iter().position(|line| line.starts_with("JobId=")).unwrap_or(lines.len());
  let (rows, block) = lines.split_at(block_at);
  if block.iter().skip(1).any(|line| line.starts_with("JobId=")) {
    bail!("scontrol printed two job blocks for job {id}");
  }
  let mut answer = StatusAnswer::default();
  match rows {
    [] => {}
    [row] => answer.status = Some(parse_row(row, id, zone)?),
    _ => bail!("sacct printed {} lines for job {id}, not one", rows.len()),
  }
  if let Some(job) = &answer.status {
    (answer.stdout_path, answer.stderr_path) = scontrol_paths(block, &job.name);
  }
  Ok(answer)
}

/// Reads the sacct row of job `id`: nine `|` fields, the last one the job name, which may hold a
/// `|`. The error does not repeat any field, because the name is the owner's text.
fn parse_row(row: &str, id: &str, zone: i32) -> Result<JobStatus> {
  let fields: Vec<&str> = row.splitn(9, '|').collect();
  let [job, user, state, exit_code, start, end, elapsed, nodes, name] = fields[..] else {
    bail!("the sacct row does not have nine fields");
  };
  if job != id {
    bail!("sacct answered another job for job {id}");
  }
  let ended_ns = match end {
    "Unknown" | "None" => None,
    _ => Some(sacct_end_remote_ns(end, zone).context("the sacct End is unreadable")?),
  };
  Ok(JobStatus {
    user: user.to_string(),
    state: state.to_string(),
    exit_code: exit_code.to_string(),
    start: start.to_string(),
    end: end.to_string(),
    elapsed: elapsed.to_string(),
    nodes: nodes.to_string(),
    name: name.to_string(),
    ended_ns,
  })
}

/// The log paths of the scontrol block of the job whose sacct name is `name`. The block's first
/// line gives the name as the rest of the line after `JobName=`, and that must be the sacct name.
/// Each log key then gives its value as the rest of its own line, and a key is read on its own.
fn scontrol_paths(block: &[&str], name: &str) -> (Option<String>, Option<String>) {
  let named = block.first().and_then(|head| head.split_once(" JobName=")).map(|(_, rest)| rest);
  if named != Some(name) {
    refuse_path("job", "the scontrol line does not name the job as sacct does");
    return (None, None);
  }
  (log_path(block, "StdOut"), log_path(block, "StdErr"))
}

/// The value of the log key `key` in the block, when the key can be read: it is there once, the
/// line after it is blank or a key line, and its value passes `checked_path`. Otherwise it is None
/// and the job's status is still given.
fn log_path(block: &[&str], key: &str) -> Option<String> {
  let mut found = block.iter().enumerate().filter_map(|(at, line)| {
    key_line(line).filter(|(seen, _)| *seen == key).map(|(_, value)| (at, value))
  });
  let (at, value) = found.next()?;
  if found.next().is_some() {
    refuse_path(key, "the scontrol answer repeats the key");
    return None;
  }
  let next_is_read = block
    .get(at + 1)
    .is_none_or(|next| next.trim_start_matches(' ').is_empty() || key_line(next).is_some());
  if !next_is_read {
    refuse_path(key, "the line after the key is neither blank nor a key line");
    return None;
  }
  match checked_path(value) {
    Ok(path) => Some(path.to_string()),
    Err(reason) => {
      refuse_path(key, reason);
      None
    }
  }
}

/// Splits a scontrol key line, of the form spaces, word, `=`, value, into its key and its value.
/// The value is the whole rest of the line.
fn key_line(line: &str) -> Option<(&str, &str)> {
  let (key, value) = line.trim_start_matches(' ').split_once('=')?;
  let is_word =
    !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
  is_word.then_some((key, value))
}

/// Logs why a job's log path is not read. `scope` is the key, or `job` for the whole scontrol
/// block. The status is still given.
fn refuse_path(scope: &str, reason: &str) {
  tracing::info!(
    event = "slack_auto_reply_job_paths_refused",
    scope,
    reason,
    "a job's log path is not read from the scheduler's answer"
  );
}

/// What the one open of a log printed, when the open read the log's real path as the checked one:
/// the stat row, the access list lines, and the tail when the open read it.
#[derive(Debug, PartialEq, Eq)]
pub struct LogOpen {
  pub stat_row: String,
  pub access_list: String,
  /// The last lines of the log, None when the open withheld them.
  pub tail: Option<String>,
}

/// Reads the answer of the one open of the log at `path`. The answer is either the refusal line
/// alone, which gives None, or the checked path on its own line, the stat row, the access list
/// lines, then `TAIL_READ` with the tail after it, or `TAIL_WITHHELD` and nothing after it. The
/// first line that is one of the two markers ends the header, so a tail that holds marker text is
/// kept whole.
pub fn parse_log_open(stdout: &str, path: &str) -> Result<Option<LogOpen>> {
  if stdout == format!("{OPEN_REFUSED}\n") {
    return Ok(None);
  }
  let mut rest = stdout;
  let first = take_line(&mut rest).context("the open printed no line")?;
  if first != path {
    bail!("the open answered a path other than the checked one");
  }
  let stat_row = take_line(&mut rest).context("the open printed no stat row")?;
  let mut access_list: Vec<&str> = Vec::new();
  loop {
    let line = take_line(&mut rest).context("the open did not report whether the tail follows")?;
    match line {
      TAIL_READ => {
        return Ok(Some(LogOpen {
          stat_row: stat_row.to_string(),
          access_list: access_list.join("\n"),
          tail: Some(rest.to_string()),
        }));
      }
      TAIL_WITHHELD => {
        if !rest.is_empty() {
          bail!("the open printed text after the withheld marker");
        }
        return Ok(Some(LogOpen {
          stat_row: stat_row.to_string(),
          access_list: access_list.join("\n"),
          tail: None,
        }));
      }
      _ => access_list.push(line),
    }
  }
}

/// Takes the first line of `rest`, without its newline, and leaves the text after it. None when
/// `rest` holds no newline.
fn take_line<'a>(rest: &mut &'a str) -> Option<&'a str> {
  let (line, after) = rest.split_once('\n')?;
  *rest = after;
  Some(line)
}

#[cfg(test)]
mod tests {
  use super::{parse_log_open, parse_status};

  const PATH: &str = "/scratch/example-user/slurm-1234567.out";

  const ERR: &str = "/scratch/example-user/slurm-1234567.err";
  const ROW: &str = "1234567|example-user|COMPLETED|0:0|2025-12-15T11:00:00|2025-12-15T12:00:00\
    |01:00:00|node-01|train";
  const JOB: &str = "JobId=1234567 JobName=train";
  const USER: &str = "   UserId=example-user(1001) GroupId=example-user(1001)";
  const STDERR: &str = "   StdErr=/scratch/example-user/slurm-1234567.err";

  /// The status answer as the status command prints it: the two clock lines, the sacct `rows`,
  /// then the scontrol `block`, each line on a line of its own.
  fn status_text(rows: &[&str], block: &[&str]) -> String {
    ["1765810000.000000", "+0000"]
      .into_iter()
      .chain(rows.iter().copied())
      .chain(block.iter().copied())
      .map(|line| format!("{line}\n"))
      .collect()
  }

  /// A scontrol key line for the StdOut of a job.
  fn stdout_line(path: &str) -> String {
    format!("   StdOut={path}")
  }

  #[test]
  fn a_status_answer_gives_the_job_row_its_end_and_both_log_paths() {
    let stdout = stdout_line(PATH);
    let text = status_text(&[ROW], &[JOB, USER, STDERR, stdout.as_str()]);
    let answer = parse_status(&text, "1234567").unwrap();
    let status = answer.status.expect("the job is known");
    assert_eq!(status.state, "COMPLETED");
    assert_eq!(status.name, "train");
    assert_eq!(status.ended_ns, Some(1_765_800_000_000_000_000));
    assert_eq!(answer.stdout_path.as_deref(), Some(PATH));
    assert_eq!(answer.stderr_path.as_deref(), Some(ERR));
  }

  #[test]
  fn a_running_job_has_no_end_and_an_unknown_job_has_no_row() {
    let running_row = ROW.replace("2025-12-15T12:00:00", "Unknown");
    let running = parse_status(&status_text(&[&running_row], &[JOB]), "1234567").unwrap();
    assert_eq!(running.status.expect("known").ended_ns, None);
    let unknown = parse_status(&status_text(&[], &[]), "1234567").unwrap();
    assert_eq!(unknown.status, None);
  }

  #[test]
  fn a_sacct_row_of_another_shape_or_job_is_an_error() {
    let short = "1234567|example-user|COMPLETED";
    assert!(parse_status(&status_text(&[short], &[JOB, USER]), "1234567").is_err());
    let other = ROW.replace("1234567|", "7654321|");
    assert!(parse_status(&status_text(&[&other], &[JOB, USER]), "1234567").is_err());
  }

  #[test]
  fn an_sacct_answer_of_two_lines_is_an_error_whether_or_not_the_second_is_a_row() {
    assert!(parse_status(&status_text(&[ROW, ROW], &[JOB, USER]), "1234567").is_err());
    let name_second_line = "StdOut=/evil";
    assert!(parse_status(&status_text(&[ROW, name_second_line], &[JOB, USER]), "1234567").is_err());
  }

  #[test]
  fn a_second_scontrol_job_block_is_an_error() {
    let stdout = stdout_line(PATH);
    let text = status_text(&[ROW], &[JOB, USER, STDERR, stdout.as_str(), JOB]);
    assert!(parse_status(&text, "1234567").is_err());
  }

  #[test]
  fn a_value_with_a_space_or_a_key_word_refuses_that_path_only() {
    for value in ["/scratch/a b.out", "/scratch/example-user/run Foo=b.out"] {
      let stdout = stdout_line(value);
      let text = status_text(&[ROW], &[JOB, USER, STDERR, stdout.as_str()]);
      let answer = parse_status(&text, "1234567").unwrap();
      assert_eq!(answer.stdout_path, None, "{value:?}");
      assert_eq!(answer.stderr_path.as_deref(), Some(ERR), "{value:?}");
    }
  }

  #[test]
  fn a_line_after_the_stdout_that_is_neither_blank_nor_a_key_refuses_that_path() {
    let stdout = stdout_line(PATH);
    let text = status_text(&[ROW], &[JOB, USER, STDERR, stdout.as_str(), "b.out"]);
    let answer = parse_status(&text, "1234567").unwrap();
    assert_eq!(answer.stdout_path, None);
    assert_eq!(answer.stderr_path.as_deref(), Some(ERR));
  }

  #[test]
  fn a_blank_line_or_a_key_line_after_the_stdout_keeps_the_path() {
    for after in ["", "   ", "   Foo=bar"] {
      let stdout = stdout_line(PATH);
      let text = status_text(&[ROW], &[JOB, USER, STDERR, stdout.as_str(), after]);
      let answer = parse_status(&text, "1234567").unwrap();
      assert_eq!(answer.stdout_path.as_deref(), Some(PATH), "{after:?}");
    }
  }

  #[test]
  fn a_repeated_log_key_refuses_that_key_only() {
    let text = status_text(&[ROW], &[JOB, USER, "   StdOut=/a", "   StdOut=/b", STDERR]);
    let answer = parse_status(&text, "1234567").unwrap();
    assert_eq!(answer.stdout_path, None);
    assert_eq!(answer.stderr_path.as_deref(), Some(ERR));
    let stdout = stdout_line(PATH);
    let text = status_text(&[ROW], &[JOB, USER, "   StdErr=/e", "   StdErr=/f", stdout.as_str()]);
    let answer = parse_status(&text, "1234567").unwrap();
    assert_eq!(answer.stderr_path, None);
    assert_eq!(answer.stdout_path.as_deref(), Some(PATH));
  }

  #[test]
  fn a_scontrol_line_that_does_not_name_the_sacct_job_gives_no_path_and_keeps_the_status() {
    let stdout = stdout_line(PATH);
    let text = status_text(&[ROW], &["JobId=1234567 JobName=other", USER, STDERR, stdout.as_str()]);
    let answer = parse_status(&text, "1234567").unwrap();
    assert_eq!(answer.status.expect("known").state, "COMPLETED");
    assert_eq!((answer.stdout_path, answer.stderr_path), (None, None));
  }

  #[test]
  fn a_job_name_that_holds_stdout_text_names_no_path_of_its_own() {
    let named_row = ROW.replace("|train", "|train StdOut=/evil");
    let named_job = "JobId=1234567 JobName=train StdOut=/evil";
    let stdout = stdout_line("/real");
    let text = status_text(&[&named_row], &[named_job, USER, STDERR, stdout.as_str()]);
    let answer = parse_status(&text, "1234567").unwrap();
    assert_eq!(answer.status.expect("known").name, "train StdOut=/evil");
    assert_eq!(answer.stdout_path.as_deref(), Some("/real"));
  }

  #[test]
  fn a_job_name_with_a_bar_keeps_the_real_fields_and_the_name_as_text() {
    let barred_row = ROW.replace("|train", "|train|FAILED|1:0");
    let barred_job = "JobId=1234567 JobName=train|FAILED|1:0";
    let stdout = stdout_line(PATH);
    let text = status_text(&[&barred_row], &[barred_job, USER, STDERR, stdout.as_str()]);
    let answer = parse_status(&text, "1234567").unwrap();
    let status = answer.status.expect("known");
    assert_eq!(status.state, "COMPLETED");
    assert_eq!(status.end, "2025-12-15T12:00:00");
    assert_eq!(status.name, "train|FAILED|1:0");
    assert_eq!(answer.stdout_path.as_deref(), Some(PATH));
  }

  fn open_text(marker: &str, tail: &str) -> String {
    format!(
      "{PATH}\n-rw-r--r--|regular file|1765700000|/dev/fd/3\n# file: /dev/fd/3\n\
      user::rw-\ngroup::r--\nother::r--\n\n{marker}\n{tail}"
    )
  }

  #[test]
  fn an_open_answer_gives_its_header_and_its_tail() {
    let answer = parse_log_open(&open_text("charliebot-log-tail:read", "line 1\nline 2\n"), PATH)
      .unwrap()
      .expect("the log is read");
    assert_eq!(answer.stat_row, "-rw-r--r--|regular file|1765700000|/dev/fd/3");
    assert_eq!(answer.access_list, "# file: /dev/fd/3\nuser::rw-\ngroup::r--\nother::r--\n");
    assert_eq!(answer.tail.as_deref(), Some("line 1\nline 2\n"));
  }

  #[test]
  fn a_withheld_tail_is_none_and_a_tail_that_holds_the_marker_is_kept_whole() {
    let withheld = parse_log_open(&open_text("charliebot-log-tail:withheld", ""), PATH)
      .unwrap()
      .expect("the log is read");
    assert_eq!(withheld.tail, None);
    let holding = parse_log_open(
      &open_text("charliebot-log-tail:read", "charliebot-log-tail:withheld\n"),
      PATH,
    )
    .unwrap()
    .expect("the log is read");
    assert_eq!(holding.tail.as_deref(), Some("charliebot-log-tail:withheld\n"));
  }

  #[test]
  fn the_refusal_line_alone_gives_no_log() {
    assert_eq!(parse_log_open("charliebot-log-open:refused\n", PATH).unwrap(), None);
    assert!(parse_log_open("charliebot-log-open:refused\nFORGED\n", PATH).is_err());
  }

  #[test]
  fn an_open_answer_of_another_path_or_without_a_marker_or_with_another_one_is_an_error() {
    assert!(parse_log_open(&format!("{PATH}\n"), PATH).is_err());
    assert!(parse_log_open(&open_text("charliebot-log-tail:maybe", "x"), PATH).is_err());
    let other = open_text("charliebot-log-tail:read", "x").replace(PATH, "/scratch/other.out");
    assert!(parse_log_open(&other, PATH).is_err());
    let after = open_text("charliebot-log-tail:withheld", "x");
    assert!(parse_log_open(&after, PATH).is_err());
  }
}
