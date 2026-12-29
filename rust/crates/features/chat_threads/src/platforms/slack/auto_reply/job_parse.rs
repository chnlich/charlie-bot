//! Reads the answers of the job source's remote commands. Each parser fails on an answer it does
//! not recognise, and the source then gives no material from that answer. An error does not repeat
//! the answer's text, because a job name or a file name in it may be one that the job's owner chose.

use anyhow::{Context, Error, Result, bail, ensure};
use charliebot_triggers::end_record::{sacct_end_remote_ns, sacct_probe_prefix};

use super::job_remote::{OPEN_REFUSED, TAIL_READ, checked_path};

/// What the status command printed about a job that the host knows.
#[derive(Debug)]
pub struct Job {
  /// The allocation-level row from sacct as one line. The job's name comes last and quoted, so that
  /// no text of it can read as another field.
  pub summary: String,
  /// The end as an epoch in ns, on the remote clock. None while the job has not ended.
  pub ended_ns: Option<i128>,
  /// The log of each stream, or why its path is not read. The status is given either way.
  pub stdout_path: Result<String>,
  pub stderr_path: Result<String>,
}

/// Reads the status answer for job `id`, None when the host does not know the job. After the two
/// lines of the remote clock and zone come the sacct rows, then the scontrol block, which starts at
/// its first `JobId=` line.
///
/// The sacct answer must be one row or none. A job name that holds a newline gives more lines,
/// which is an error. The one exception is a job name whose second line starts with `JobId=`: that
/// line starts the scontrol block, so no extra sacct line is left. When scontrol still lists the
/// job, its own block makes a second block, which is an error. When scontrol no longer lists it,
/// the owner of the job can forge the status answer of that own job through such a name. The path
/// that block names still passes every access check, and the owner may name any path as the job's
/// log. This is accepted.
pub fn parse_status(stdout: &str, id: &str) -> Result<Option<Job>> {
  let zone = sacct_probe_prefix(stdout).zone_seconds.context("the remote zone is unreadable")?;
  let lines: Vec<&str> = stdout.lines().skip(2).collect();
  let block_at = lines.iter().position(|line| line.starts_with("JobId=")).unwrap_or(lines.len());
  let (rows, block) = lines.split_at(block_at);
  if block.iter().skip(1).any(|line| line.starts_with("JobId=")) {
    bail!("scontrol printed two job blocks for job {id}");
  }
  let row = match rows {
    [] => return Ok(None),
    [row] => row,
    _ => bail!("sacct printed {} lines for job {id}, not one", rows.len()),
  };
  // The job name is the last field, because it may hold a `|`.
  let fields: Vec<&str> = row.splitn(9, '|').collect();
  let [job, user, state, exit_code, start, end, elapsed, nodes, name] = fields[..] else {
    bail!("the sacct row does not have nine fields");
  };
  ensure!(job == id, "sacct answered another job for job {id}");
  let ended_ns = match end {
    "Unknown" | "None" => None,
    _ => Some(sacct_end_remote_ns(end, zone).context("the sacct End is unreadable")?),
  };
  Ok(Some(Job {
    summary: format!(
      "job {id}: state {state}, exit code {exit_code}, user {user}, start {start}, end {end}, \
       elapsed {elapsed}, nodes {nodes}, name {name:?}"
    ),
    ended_ns,
    stdout_path: log_path(block, name, "StdOut"),
    stderr_path: log_path(block, name, "StdErr"),
  }))
}

/// The value of the log key `key` in the scontrol block of the job whose sacct name is `name`. The
/// block's first line gives the name as the rest of the line after `JobName=`, and that must be the
/// sacct name. The key is there once, and the line after it is blank or a key line, so that no
/// value which holds a newline is read in part.
fn log_path(block: &[&str], name: &str, key: &str) -> Result<String> {
  let named = block.first().and_then(|head| head.split_once(" JobName=")).map(|(_, rest)| rest);
  ensure!(named == Some(name), "the scontrol line does not name the job as sacct does");
  let found: Vec<(usize, &str)> = block
    .iter()
    .enumerate()
    .filter_map(|(at, line)| {
      key_line(line).filter(|(seen, _)| *seen == key).map(|(_, value)| (at, value))
    })
    .collect();
  let [(at, value)] = found[..] else {
    bail!("the scontrol answer names the key {} times, not once", found.len());
  };
  let ends_there = block
    .get(at + 1)
    .is_none_or(|next| next.trim_start_matches(' ').is_empty() || key_line(next).is_some());
  ensure!(ends_there, "the line after the key is neither blank nor a key line");
  checked_path(value).map(str::to_string).map_err(Error::msg)
}

/// Splits a scontrol key line, of the form spaces, word, `=`, value, into its key and its value.
/// The value is the whole rest of the line.
fn key_line(line: &str) -> Option<(&str, &str)> {
  let (key, value) = line.trim_start_matches(' ').split_once('=')?;
  let is_word =
    !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
  is_word.then_some((key, value))
}

/// What the one open of a log printed, when the open read the log's real path as the checked one.
#[derive(Debug)]
pub struct LogOpen<'a> {
  pub stat_row: &'a str,
  pub access_list: &'a str,
  /// The last lines of the log.
  pub tail: &'a str,
}

/// Reads the answer of the one open of the log at `path`: the checked path on its own line, the
/// stat row, the access list lines, then `TAIL_READ` with the tail after it. The first such marker
/// ends the header, so a tail that holds marker text is kept whole. The refusal line alone, and an
/// open that withheld the tail, are errors.
pub fn parse_log_open<'a>(stdout: &'a str, path: &str) -> Result<LogOpen<'a>> {
  if stdout == format!("{OPEN_REFUSED}\n") {
    bail!("the log is not at the path whose directories passed");
  }
  let (stat_row, rest) = stdout
    .strip_prefix(path)
    .and_then(|rest| rest.strip_prefix('\n'))
    .context("the open answered a path other than the checked one")?
    .split_once('\n')
    .context("the open printed no stat row")?;
  let (access_list, tail) =
    rest.split_once(&format!("\n{TAIL_READ}\n")).context("the open did not read the tail")?;
  Ok(LogOpen { stat_row, access_list, tail })
}

#[cfg(test)]
mod tests {
  use super::{Job, Result, parse_log_open, parse_status};

  const OUT: &str = "/logs/slurm-1234567.out";
  const ERR: &str = "/logs/slurm-1234567.err";
  /// The status answer as the status command prints it: the two clock lines, the sacct row, then
  /// the scontrol block.
  const STATUS: &str = "1765810000.000000\n+0000\n\
    1234567|example-user|COMPLETED|0:0|2025-12-15T11:00:00|2025-12-15T12:00:00|01:00:00|node-01|train\n\
    JobId=1234567 JobName=train\n   UserId=example-user(1001)\n   \
    StdErr=/logs/slurm-1234567.err\n   StdOut=/logs/slurm-1234567.out\n";

  /// Reads the status answer with `from` replaced by `to`.
  fn status_with(from: &str, to: &str) -> Result<Option<Job>> {
    assert!(STATUS.contains(from), "{from:?}");
    parse_status(&STATUS.replace(from, to), "1234567")
  }

  #[test]
  fn a_status_answer_gives_the_job_on_one_line_and_its_end_on_the_remote_clock() {
    let job = status_with("+0000", "-0100").unwrap().expect("known");
    assert_eq!(
      job.summary,
      "job 1234567: state COMPLETED, exit code 0:0, user example-user, start 2025-12-15T11:00:00, \
       end 2025-12-15T12:00:00, elapsed 01:00:00, nodes node-01, name \"train\""
    );
    assert_eq!(job.ended_ns, Some(1_765_803_600_000_000_000));
    let running = status_with("2025-12-15T12:00:00", "Unknown").unwrap().expect("known");
    assert_eq!(running.ended_ns, None);
    assert!(parse_status("1765810000.000000\n+0000\n", "1234567").unwrap().is_none());
  }

  #[test]
  fn an_answer_that_is_not_one_row_of_the_job_and_one_block_is_an_error() {
    for (from, to) in [
      ("+0000", "UTC"),
      ("|01:00:00|node-01|train", ""),
      ("1234567|example-user", "7654321|example-user"),
      ("2025-12-15T12:00:00", "noon"),
      ("|train\n", "|train\nStdOut=/evil\n"),
      ("|train\n", "|train\nJobId=1234567 JobName=train\n"),
    ] {
      assert!(status_with(from, to).is_err(), "{to:?}");
    }
  }

  #[test]
  fn a_log_path_is_read_whole_from_its_one_key_line_and_each_stream_stands_alone() {
    let stdout_line = "   StdOut=/logs/slurm-1234567.out\n";
    for (from, to, out, err) in [
      ("", "", Some(OUT), Some(ERR)),
      (OUT, "/logs/a b.out", None, Some(ERR)),
      (OUT, "/logs/run Foo=b.out", None, Some(ERR)),
      (stdout_line, "", None, Some(ERR)),
      (stdout_line, "   StdOut=/logs/a\nb.out\n", None, Some(ERR)),
      (stdout_line, "   StdOut=/logs/a\nb c=d\n", None, Some(ERR)),
      (stdout_line, "   StdOut=/logs/a\n\n", Some("/logs/a"), Some(ERR)),
      (stdout_line, "   StdOut=/logs/a\n   \n", Some("/logs/a"), Some(ERR)),
      (stdout_line, "   StdOut=/logs/a\n   Foo=bar\n", Some("/logs/a"), Some(ERR)),
      (stdout_line, "   StdOut=/logs/a\n   StdOut=/logs/b\n", None, Some(ERR)),
      ("   StdErr=", "   StdErr=/e\n   StdErr=", Some(OUT), None),
      ("JobName=train", "JobName=other", None, None),
      ("train\n", "train StdOut=/evil\n", Some(OUT), Some(ERR)),
      ("train\n", "train|FAILED|1:0\n", Some(OUT), Some(ERR)),
    ] {
      let job = status_with(from, to).unwrap().expect("the status is given either way");
      assert!(job.summary.starts_with("job 1234567: state COMPLETED, "), "{to:?}");
      assert_eq!(job.stdout_path.ok().as_deref(), out, "{to:?}");
      assert_eq!(job.stderr_path.ok().as_deref(), err, "{to:?}");
    }
  }

  #[test]
  fn an_open_answer_gives_its_header_and_its_whole_tail_or_an_error() {
    let text = |marker: &str, tail: &str| {
      format!(
        "{OUT}\n-rw-r--r--|regular file|17|/dev/fd/3\n# file: /dev/fd/3\nuser::rw-\n\n{marker}\n{tail}"
      )
    };
    let read = text("charliebot-log-tail:read", "one\ncharliebot-log-tail:read\n");
    let answer = parse_log_open(&read, OUT).unwrap();
    assert_eq!(answer.stat_row, "-rw-r--r--|regular file|17|/dev/fd/3");
    assert_eq!(answer.access_list, "# file: /dev/fd/3\nuser::rw-\n");
    assert_eq!(answer.tail, "one\ncharliebot-log-tail:read\n");
    for refused in [
      "charliebot-log-open:refused\n".to_string(),
      format!("{OUT}\n"),
      text("charliebot-log-tail:withheld", ""),
      text("charliebot-log-tail:maybe", "x"),
      read.replace(OUT, "/logs/other.out"),
      read.replace(OUT, &format!("{OUT}x")),
    ] {
      assert!(parse_log_open(&refused, OUT).is_err(), "{refused:?}");
    }
  }
}
