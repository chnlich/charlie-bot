//! The Slurm job source: the status and the readable log of each job a burst names, from the hosts
//! that `slack.auto_reply_job_hosts` lists. The remote commands come from `job_remote`, the access
//! rules from `job_access`, and their answers are read by `job_parse`. The source gives each answer
//! to the writer as material labelled with the alias of its host.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use charliebot_core::ssh;
use tokio::process::Command;

use super::decision::SourceKind;
use super::fixed_text::Unread;
use super::job_access::{LogAccess, directories, log};
use super::job_ids::{MAX_JOB_IDS, job_ids};
use super::job_parse::{JobStatus, parse_log_open, parse_status};
use super::job_remote::{
  DESCRIPTOR, checked_path, directory_access_command, directory_levels, directory_mode_command,
  open_command, resolve_command, resolved_path, status_command,
};
use super::material::{Item, MAX_ITEM_CHARS};
use super::ts::SlackTs;

/// The longest one ssh run may take, from its start to its output. The remote open ends within its
/// own limit before it.
const SSH_TIMEOUT: Duration = Duration::from_secs(30);
/// The exit status that ssh gives when its own connection fails, as opposed to the remote
/// command's.
const SSH_FAILED: i32 = 255;
/// The exit status of `timeout` when it ends the remote open at its limit.
const TIMED_OUT: i32 = 124;
/// The most items of one log stream the writer reads. The earliest lines go first.
const MAX_LOG_ITEMS: usize = 8;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
/// The time a backfill allows between a cluster time and the message's time. A job's end and a
/// log's last change come from the cluster's clock, and the message's time from Slack's, and the
/// two clocks may not agree. A cluster time closer than this to the message is not taken as settled
/// before it.
const CLOCK_MARGIN_NS: i128 = 60 * NANOS_PER_SECOND;

/// When the job material is read. A live decision reads the jobs as they are now. A backfill
/// answers a message that came at the given time: a job counts only when it ended, and a log counts
/// only when it last changed, at least `CLOCK_MARGIN_NS` before that message.
#[derive(Clone, Copy, Debug)]
pub enum JobTime {
  Live,
  Backfill(SlackTs),
}

/// The job source over the configured hosts. It starts no ssh process while no host is configured.
pub struct JobSource {
  hosts: Vec<String>,
  ssh: String,
}

/// What the job source gives for one burst.
#[derive(Default)]
pub struct JobMaterial {
  pub items: Vec<Item>,
  /// The jobs that a failed read left unread, each id once.
  pub unread: Vec<(String, Unread)>,
}

impl JobMaterial {
  /// Records what of job `id` was not read. A job with no status read on one host stays that way.
  fn note_unread(&mut self, id: &str, unread: Unread) {
    match self.unread.iter_mut().find(|(job, _)| job == id) {
      Some((_, held)) if unread == Unread::StatusAndLog => *held = unread,
      Some(_) => {}
      None => self.unread.push((id.to_string(), unread)),
    }
  }
}

/// One reading of a job on one host: the items it gave, and the read that failed, if one did.
struct Reading {
  items: Vec<Item>,
  failed: Option<(Unread, anyhow::Error)>,
}

/// One remote command's outcome: how it exited, and what it wrote.
struct Remote {
  success: bool,
  code: Option<i32>,
  stdout: String,
  stderr: String,
}

impl JobSource {
  /// The source over `hosts`, which must be plain ssh aliases, run through the `ssh` program.
  pub fn new(hosts: Vec<String>, ssh: String) -> Result<JobSource> {
    if let Some(host) = hosts.iter().find(|host| !plain_alias(host)) {
      bail!("slack.auto_reply_job_hosts entry {host:?} is not a plain ssh alias");
    }
    Ok(JobSource { hosts, ssh })
  }

  /// The job material for the jobs `text` names, read at `time`: each host's status of a job, and
  /// each log that every user can read. Each item is dated `as_of`. No item when no host is
  /// configured, when the burst names no job or when no host knows a job.
  ///
  /// A failed read of a job is read again, once in the whole burst, so that a dead host cannot use
  /// up the time in which a reply may go out. A read that stays failed is in `unread`. When it is a
  /// status read, or when a status answer is refused, the burst gets no job item at all.
  pub async fn material(&self, text: &str, time: JobTime, as_of: SlackTs) -> JobMaterial {
    let mut material = JobMaterial::default();
    if self.hosts.is_empty() {
      return material;
    }
    let ids = job_ids(text);
    if ids.len() > MAX_JOB_IDS {
      tracing::info!(
        event = "slack_auto_reply_job_ids_capped",
        named = ids.len(),
        read = MAX_JOB_IDS,
        "the burst names more jobs than the job source reads"
      );
    }
    let cutoff_ns = match time {
      JobTime::Live => None,
      JobTime::Backfill(ts) => Some(i128::from(ts.as_micros()) * 1_000),
    };
    let mut second_read_left = true;
    for id in ids.iter().take(MAX_JOB_IDS) {
      for host in &self.hosts {
        let mut reading = self.lookup(host, id, cutoff_ns, as_of).await;
        if let Ok(Reading { items, failed: Some((unread, error)) }) = &reading
          && second_read_left
        {
          second_read_left = false;
          read_failed(host, id, error, false);
          let again = self.lookup(host, id, cutoff_ns, as_of).await;
          match &again {
            Ok(Reading { failed: Some((_, error)), .. }) => read_failed(host, id, error, true),
            Ok(_) => {}
            // A refused answer ends the burst's job items below, and the first failure stands.
            Err(_) => material.note_unread(id, *unread),
          }
          // A status that the first reading gave stays when the second one fails on the status.
          let status_lost = !items.is_empty()
            && matches!(&again, Ok(Reading { failed: Some((Unread::StatusAndLog, _)), .. }));
          if !status_lost {
            reading = again;
          }
        } else if let Ok(Reading { failed: Some((_, error)), .. }) = &reading {
          read_failed(host, id, error, false);
        }
        match reading {
          Ok(Reading { items, failed }) => {
            if let Some((unread, _)) = failed {
              material.note_unread(id, unread);
              if unread == Unread::StatusAndLog {
                material.items.clear();
                return material;
              }
            }
            material.items.extend(items);
          }
          Err(error) => {
            tracing::warn!(
              event = "slack_auto_reply_job_status_refused",
              host = %host,
              job = %id,
              error = %format!("{error:#}"),
              "a job status answer is refused, so the burst gets no job item"
            );
            material.items.clear();
            return material;
          }
        }
      }
    }
    material
  }

  /// One reading of job `id` on one host, its items dated `as_of`. `cutoff_ns` is the message's
  /// time for a backfill, None when live. An error is a status answer that cannot be read.
  async fn lookup(
    &self,
    host: &str,
    id: &str,
    cutoff_ns: Option<i128>,
    as_of: SlackTs,
  ) -> Result<Reading> {
    let mut reading = Reading { items: Vec::new(), failed: None };
    let answer = match self.run(host, &status_command(id)).await {
      Ok(answer) if answer.success => answer,
      Ok(answer) => {
        let error = anyhow!("the status command exited non-zero: {}", answer.stderr.trim());
        reading.failed = Some((Unread::StatusAndLog, error));
        return Ok(reading);
      }
      Err(error) => {
        reading.failed = Some((Unread::StatusAndLog, error));
        return Ok(reading);
      }
    };
    let status = parse_status(&answer.stdout, id)?;
    let Some(job) = status.status else {
      return Ok(reading);
    };
    if cutoff_ns.is_some_and(|cutoff| !ended_before(&job, cutoff)) {
      return Ok(reading);
    }
    reading.items.push(status_item(host, id, &job, as_of));
    let mut read: Vec<String> = Vec::new();
    for (stream, path) in [("stdout", status.stdout_path), ("stderr", status.stderr_path)] {
      let Some(path) = path else {
        no_log(host, id, stream, "the job names no path for this stream");
        continue;
      };
      if read.contains(&path) {
        continue;
      }
      match self.log_tail(host, id, stream, &path, cutoff_ns).await {
        Ok(Some(text)) => reading.items.extend(log_items(host, id, stream, &text, as_of)),
        Ok(None) => {}
        Err(error) => {
          reading.failed = Some((Unread::Log, error));
          break;
        }
      }
      read.push(path);
    }
    Ok(reading)
  }

  /// The last lines of one log stream, when every user can read the log. None when the log is
  /// refused: the refusal or the unreadable answer is logged with its reason. An error is a failed
  /// read: ssh, the directory commands or the open's time limit.
  async fn log_tail(
    &self,
    host: &str,
    id: &str,
    stream: &str,
    raw: &str,
    cutoff_ns: Option<i128>,
  ) -> Result<Option<String>> {
    let path = match checked_path(raw) {
      Ok(path) => path,
      Err(reason) => return Ok(no_log(host, id, stream, reason)),
    };
    let resolved = self.run(host, &resolve_command(path)).await?;
    if !resolved.success {
      return Ok(no_log(host, id, stream, "the log path does not resolve"));
    }
    let real = match resolved_path(&resolved.stdout) {
      Ok(path) => path,
      Err(reason) => return Ok(no_log(host, id, stream, reason)),
    };
    let dirs = directory_levels(real);
    let mode = self.run(host, &directory_mode_command(&dirs)).await?;
    let list = self.run(host, &directory_access_command(&dirs)).await?;
    if !mode.success || !list.success {
      bail!("the directory mode or access list command failed");
    }
    match directories(&mode.stdout, &list.stdout, &dirs) {
      Ok(None) => {}
      Ok(Some(reason)) => return Ok(no_log(host, id, stream, &reason)),
      Err(error) => return Ok(no_log(host, id, stream, &format!("{error:#}"))),
    }
    // The one open holds the log on a descriptor, and every check of the log below reads that
    // descriptor. The open answers only when the descriptor's real path is the checked one.
    let opened = self.run(host, &open_command(real)).await?;
    if opened.code == Some(TIMED_OUT) {
      bail!("the log open did not end within its limit");
    }
    if !opened.success {
      return Ok(no_log(host, id, stream, "the log open did not finish or was refused"));
    }
    let answer = match parse_log_open(&opened.stdout, real) {
      Ok(Some(answer)) => answer,
      Ok(None) => {
        return Ok(no_log(host, id, stream, "the log is not at the path whose directories passed"));
      }
      Err(error) => return Ok(no_log(host, id, stream, &format!("{error:#}"))),
    };
    let modified_secs = match log(&answer.stat_row, &answer.access_list, DESCRIPTOR) {
      Ok(LogAccess::Readable { modified_secs }) => modified_secs,
      Ok(LogAccess::Refused(reason)) => return Ok(no_log(host, id, stream, &reason)),
      Err(error) => return Ok(no_log(host, id, stream, &format!("{error:#}"))),
    };
    let changed_ns = i128::from(modified_secs) * NANOS_PER_SECOND;
    if cutoff_ns.is_some_and(|cutoff| !settled_before(changed_ns, cutoff)) {
      return Ok(no_log(
        host,
        id,
        stream,
        "the log changed too close to the message to be settled",
      ));
    }
    let Some(tail) = answer.tail else {
      return Ok(no_log(host, id, stream, "the open withheld the tail"));
    };
    Ok(Some(tail))
  }

  /// Runs one fixed remote command on `host` over ssh, without a prompt and within `SSH_TIMEOUT`.
  /// An ssh failure, such as no connection, a signal or a program that does not start, is an error. A
  /// non-zero exit of the remote command is in the result.
  async fn run(&self, host: &str, remote: &str) -> Result<Remote> {
    // The arguments after the program name: ssh's options, the host and the remote command.
    let args = ssh::fresh_argv(host, &[remote]);
    let child = Command::new(&self.ssh).args(&args[1..]).kill_on_drop(true).output();
    let output = tokio::time::timeout(SSH_TIMEOUT, child)
      .await
      .with_context(|| format!("ssh to {host} did not finish within {}s", SSH_TIMEOUT.as_secs()))?
      .with_context(|| format!("start {}", self.ssh))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let code = output.status.code();
    if code.is_none_or(|code| code == SSH_FAILED) {
      bail!("ssh to {host} failed ({}): {}", output.status, stderr.trim());
    }
    Ok(Remote {
      success: output.status.success(),
      code,
      stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
      stderr,
    })
  }
}

/// The end of the second that starts at `ns`. Times are read in whole seconds, so an event anywhere
/// in that second is taken to have happened at its end, the latest it can have been.
fn second_end(ns: i128) -> i128 {
  ns + NANOS_PER_SECOND
}

/// Whether a backfill may give `job`: it ended settled before the message at `cutoff_ns`. A running
/// job has no end, so it is not given.
fn ended_before(job: &JobStatus, cutoff_ns: i128) -> bool {
  job.ended_ns.is_some_and(|ended| settled_before(ended, cutoff_ns))
}

/// Whether the cluster time at `ns` is settled before the message at `cutoff_ns`: the second of
/// `ns` ends at least `CLOCK_MARGIN_NS` before the message.
fn settled_before(ns: i128, cutoff_ns: i128) -> bool {
  second_end(ns) + CLOCK_MARGIN_NS <= cutoff_ns
}

/// Logs one failed read of a job. `second_read` says that it was the burst's one second read.
fn read_failed(host: &str, id: &str, error: &anyhow::Error, second_read: bool) {
  tracing::warn!(
    event = "slack_auto_reply_job_read_failed",
    host = %host,
    job = %id,
    error = %format!("{error:#}"),
    second_read,
    "a job read failed"
  );
}

/// Logs why one log stream is left out, and returns None for it.
fn no_log(host: &str, id: &str, stream: &str, reason: &str) -> Option<String> {
  tracing::info!(
    event = "slack_auto_reply_job_log_skipped",
    host = %host,
    job = %id,
    stream,
    reason,
    "a job log is not given to the auto-reply"
  );
  None
}

/// Whether `host` is a plain ssh alias: a letter or digit first, then letters, digits, `.`, `_` or
/// `-`, at most 63 characters. It has no user, port or option part.
fn plain_alias(host: &str) -> bool {
  host.len() <= 63
    && host.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
    && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The status of a job as one item. The job's name comes last and quoted, so that no text of it
/// can read as another field.
fn status_item(host: &str, id: &str, job: &JobStatus, as_of: SlackTs) -> Item {
  Item {
    kind: SourceKind::JobStatus,
    text: format!(
      "job {id}: state {}, exit code {}, user {}, start {}, end {}, elapsed {}, nodes {}, name {:?}",
      job.state, job.exit_code, job.user, job.start, job.end, job.elapsed, job.nodes, job.name
    ),
    link: None,
    time: as_of,
    context_only: false,
    host: Some(host.to_string()),
  }
}

/// A log's last lines as material items. Each item holds at most `MAX_ITEM_CHARS` characters,
/// headed by the job and the stream, so that no line is cut by the writer's limit. The writer reads
/// the last `MAX_LOG_ITEMS` items.
fn log_items(host: &str, id: &str, stream: &str, text: &str, as_of: SlackTs) -> Vec<Item> {
  let header = format!("job {id} {stream} log, last lines:\n");
  let room = MAX_ITEM_CHARS - header.chars().count();
  let chars: Vec<char> = text.chars().collect();
  let chunks: Vec<String> = chars
    .chunks(room)
    .map(|chunk| format!("{header}{}", chunk.iter().collect::<String>()))
    .collect();
  let skip = chunks.len().saturating_sub(MAX_LOG_ITEMS);
  chunks
    .into_iter()
    .skip(skip)
    .map(|text| Item {
      kind: SourceKind::JobLog,
      text,
      link: None,
      time: as_of,
      context_only: false,
      host: Some(host.to_string()),
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::{CLOCK_MARGIN_NS, MAX_LOG_ITEMS, log_items, plain_alias, second_end, settled_before};
  use crate::platforms::slack::auto_reply::material::MAX_ITEM_CHARS;
  use crate::platforms::slack::auto_reply::ts::SlackTs;

  #[test]
  fn a_cluster_time_is_settled_only_when_its_second_ends_the_clock_margin_before_the_message() {
    let cutoff = 1_765_810_000_000_000_000_i128;
    assert!(settled_before(cutoff - CLOCK_MARGIN_NS - 1_000_000_000, cutoff));
    assert!(!settled_before(cutoff - CLOCK_MARGIN_NS, cutoff));
  }

  #[test]
  fn only_plain_ssh_aliases_are_hosts() {
    for alias in ["cluster-a", "gpu.cluster_2", "a"] {
      assert!(plain_alias(alias), "{alias}");
    }
    for alias in ["", "-cluster", "user@cluster", "cluster:22", "cluster a", "cluster/x", "a;b"] {
      assert!(!plain_alias(alias), "{alias:?}");
    }
  }

  #[test]
  fn a_whole_second_ends_at_the_end_of_that_second() {
    assert_eq!(second_end(1_765_810_000_000_000_000), 1_765_810_001_000_000_000);
  }

  #[test]
  fn a_long_log_is_items_each_within_the_writer_limit_and_keeps_its_last_lines() {
    let text: String = (0..2_000).map(|n| format!("line {n}\n")).collect();
    let items =
      log_items("cluster-a", "1234567", "stdout", &text, SlackTs::from_secs(1_765_800_000));
    assert_eq!(items.len(), MAX_LOG_ITEMS);
    assert!(items.iter().all(|item| item.text.chars().count() <= MAX_ITEM_CHARS));
    assert!(items.last().expect("an item").text.contains("line 1999"));
    assert!(items.iter().all(|item| item.host.as_deref() == Some("cluster-a")));
  }
}
