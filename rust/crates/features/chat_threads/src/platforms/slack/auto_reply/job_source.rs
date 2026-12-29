//! The Slurm job source: the status and the readable log of each job a burst names, from the hosts
//! that `slack.auto_reply_job_hosts` lists. The remote commands come from `job_remote`, the access
//! rules from `job_access`, and their answers are read by `job_parse`. The source gives each answer
//! to the writer as material labelled with the alias of its host.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use charliebot_core::ssh;
use tokio::process::Command;

use super::decision::SourceKind;
use super::fixed_text::Unread;
use super::job_access::{check_directories, readable_log_change};
use super::job_ids::{MAX_JOB_IDS, job_ids};
use super::job_parse::{parse_log_open, parse_status};
use super::job_remote::{
  LOG_OPEN_SECS, directory_access_command, directory_levels, directory_mode_command, open_command,
  resolve_command, resolved_path, status_command,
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

/// One remote command's outcome: its exit status, and what it wrote.
struct Remote {
  code: i32,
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

  /// The job material for the jobs `text` names: each host's status of a job, and each log that
  /// every user can read. Each item is dated `as_of`. No item when no host is configured, when the
  /// burst names no job or when no host knows a job.
  ///
  /// A live decision has no `cutoff` and reads the jobs as they are now. A backfill's cutoff is the
  /// time of the message it answers: a job counts only when it ended, and a log counts only when it
  /// last changed, at least `CLOCK_MARGIN_NS` before that time.
  ///
  /// A failed read of a job is read again, once in the whole burst, so that a dead host cannot use
  /// up the time in which a reply may go out. A read that stays failed is in `unread`. When it is a
  /// status read, or when a status answer is refused, the burst gets no job item at all.
  pub async fn material(&self, text: &str, cutoff: Option<SlackTs>, as_of: SlackTs) -> JobMaterial {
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
    let cutoff_ns = cutoff.map(|ts| i128::from(ts.as_micros()) * 1_000);
    let mut second_read_left = true;
    for id in ids.iter().take(MAX_JOB_IDS) {
      for host in &self.hosts {
        let mut reading = self.lookup(host, id, cutoff_ns, as_of, false).await;
        if let Ok((_, Some(unread))) = reading
          && second_read_left
        {
          second_read_left = false;
          let again = self.lookup(host, id, cutoff_ns, as_of, true).await;
          if again.is_err() {
            // A refused answer ends the burst's job items below, and the first failure stands.
            material.note_unread(id, unread);
          }
          // A status that the first reading gave stays when the second one fails on the status.
          if unread == Unread::StatusAndLog || !matches!(again, Ok((_, Some(Unread::StatusAndLog))))
          {
            reading = again;
          }
        }
        match reading {
          Ok((items, unread)) => {
            if let Some(unread) = unread {
              material.note_unread(id, unread);
            }
            if unread != Some(Unread::StatusAndLog) {
              material.items.extend(items);
              continue;
            }
          }
          Err(error) => tracing::warn!(
            event = "slack_auto_reply_job_status_refused",
            host = %host,
            job = %id,
            error = %format!("{error:#}"),
            "a job status answer is refused, so the burst gets no job item"
          ),
        }
        material.items.clear();
        return material;
      }
    }
    material
  }

  /// One reading of job `id` on one host: its items, dated `as_of`, and what a failed read left
  /// unread, which is logged. `cutoff_ns` is the message's time for a backfill, None when live.
  /// `second_read` says that this is the burst's one second read. An error is a status answer that
  /// cannot be read.
  async fn lookup(
    &self,
    host: &str,
    id: &str,
    cutoff_ns: Option<i128>,
    as_of: SlackTs,
    second_read: bool,
  ) -> Result<(Vec<Item>, Option<Unread>)> {
    let failed = |error: anyhow::Error| {
      tracing::warn!(
        event = "slack_auto_reply_job_read_failed",
        host = %host,
        job = %id,
        error = %format!("{error:#}"),
        second_read,
        "a job read failed"
      );
    };
    let answer = self.run(host, &status_command(id)).await.and_then(|answer| {
      ensure!(answer.code == 0, "the status command exited non-zero: {}", answer.stderr.trim());
      Ok(answer)
    });
    let answer = match answer {
      Ok(answer) => answer,
      Err(error) => {
        failed(error);
        return Ok((Vec::new(), Some(Unread::StatusAndLog)));
      }
    };
    let Some(job) = parse_status(&answer.stdout, id)? else {
      return Ok((Vec::new(), None));
    };
    // A running job has no end, so a backfill does not give it.
    if cutoff_ns.is_some_and(|cutoff| !job.ended_ns.is_some_and(|end| settled_before(end, cutoff)))
    {
      return Ok((Vec::new(), None));
    }
    let item = |kind, text| Item {
      kind,
      text,
      link: None,
      time: as_of,
      context_only: false,
      host: Some(host.to_string()),
    };
    let mut items = vec![item(SourceKind::JobStatus, job.summary)];
    let one_log = matches!((&job.stdout_path, &job.stderr_path), (Ok(out), Ok(err)) if out == err);
    let streams = [("stdout", job.stdout_path), ("stderr", job.stderr_path)];
    for (stream, path) in streams.into_iter().take(if one_log { 1 } else { 2 }) {
      let tail = match path {
        Ok(path) => self.log_tail(host, &path, cutoff_ns).await,
        Err(refusal) => Ok(Err(refusal)),
      };
      match tail {
        Ok(Ok(tail)) => {
          items.extend(
            log_chunks(id, stream, &tail).into_iter().map(|text| item(SourceKind::JobLog, text)),
          );
        }
        Ok(Err(refusal)) => tracing::info!(
          event = "slack_auto_reply_job_log_skipped",
          host = %host,
          job = %id,
          stream,
          reason = %format!("{refusal:#}"),
          "a job log is not given to the auto-reply"
        ),
        Err(error) => {
          failed(error);
          return Ok((items, Some(Unread::Log)));
        }
      }
    }
    Ok((items, None))
  }

  /// The last lines of the log at `path`, when every user can read the log. The inner error is the
  /// reason that the log is refused. The outer error is a failed read: ssh, the directory commands
  /// or the open's time limit.
  async fn log_tail(
    &self,
    host: &str,
    path: &str,
    cutoff_ns: Option<i128>,
  ) -> Result<Result<String>> {
    let resolved = self.run(host, &resolve_command(path)).await?;
    if resolved.code != 0 {
      return Ok(Err(anyhow!("the log path does not resolve")));
    }
    let real = match resolved_path(&resolved.stdout) {
      Ok(real) => real,
      Err(reason) => return Ok(Err(anyhow!(reason))),
    };
    let dirs = directory_levels(real);
    let mode = self.run(host, &directory_mode_command(&dirs)).await?;
    let list = self.run(host, &directory_access_command(&dirs)).await?;
    if mode.code != 0 || list.code != 0 {
      bail!("the directory mode or access list command failed");
    }
    if let Err(refusal) = check_directories(&mode.stdout, &list.stdout, &dirs) {
      return Ok(Err(refusal));
    }
    // The one open holds the log on a descriptor, and every check of the log reads that descriptor.
    // The open answers only when the descriptor's real path is the checked one.
    let opened = self.run(host, &open_command(real, LOG_OPEN_SECS)).await?;
    if opened.code == TIMED_OUT {
      bail!("the log open did not end within its limit");
    }
    Ok(opened_tail(&opened, real, cutoff_ns))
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
    let Some(code) = output.status.code().filter(|code| *code != SSH_FAILED) else {
      bail!("ssh to {host} failed ({}): {}", output.status, stderr.trim());
    };
    Ok(Remote { code, stdout: String::from_utf8_lossy(&output.stdout).into_owned(), stderr })
  }
}

/// The tail that the one open of the log at `path` answered, when every user can read the log and,
/// for a backfill, the log last changed settled before the message at `cutoff_ns`.
fn opened_tail(opened: &Remote, path: &str, cutoff_ns: Option<i128>) -> Result<String> {
  ensure!(opened.code == 0, "the log open did not finish or was refused");
  let answer = parse_log_open(&opened.stdout, path)?;
  let changed_secs = readable_log_change(answer.stat_row, answer.access_list)?;
  let changed_ns = i128::from(changed_secs) * NANOS_PER_SECOND;
  if cutoff_ns.is_some_and(|cutoff| !settled_before(changed_ns, cutoff)) {
    bail!("the log changed too close to the message to be settled");
  }
  Ok(answer.tail.to_string())
}

/// Whether the cluster time at `ns` is settled before the message at `cutoff_ns`: the second of
/// `ns` ends at least `CLOCK_MARGIN_NS` before the message. Times are read in whole seconds, so an
/// event anywhere in that second is taken to have happened at its end, the latest it can have been.
fn settled_before(ns: i128, cutoff_ns: i128) -> bool {
  ns + NANOS_PER_SECOND + CLOCK_MARGIN_NS <= cutoff_ns
}

/// Whether `host` is a plain ssh alias: a letter or digit first, then letters, digits, `.`, `_` or
/// `-`, at most 63 characters. It has no user, port or option part.
fn plain_alias(host: &str) -> bool {
  host.len() <= 63
    && host.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
    && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// A log's last lines as the texts of its material items, the last `MAX_LOG_ITEMS` of them. Each
/// text holds at most `MAX_ITEM_CHARS` characters, headed by the job and the stream, so that no line
/// is cut by the writer's limit.
fn log_chunks(id: &str, stream: &str, log: &str) -> Vec<String> {
  let header = format!("job {id} {stream} log, last lines:\n");
  let chars: Vec<char> = log.chars().collect();
  let chunks = chars.chunks(MAX_ITEM_CHARS - header.chars().count());
  let skip = chunks.len().saturating_sub(MAX_LOG_ITEMS);
  chunks.skip(skip).map(|chunk| header.chars().chain(chunk.iter().copied()).collect()).collect()
}

#[cfg(test)]
mod tests {
  use super::{CLOCK_MARGIN_NS, JobSource, MAX_LOG_ITEMS, log_chunks, settled_before};
  use crate::platforms::slack::auto_reply::material::MAX_ITEM_CHARS;

  #[test]
  fn a_cluster_time_is_settled_only_when_its_second_ends_the_clock_margin_before_the_message() {
    let cutoff = 1_765_810_000_000_000_000_i128;
    assert!(settled_before(cutoff - CLOCK_MARGIN_NS - 1_000_000_000, cutoff));
    assert!(!settled_before(cutoff - CLOCK_MARGIN_NS, cutoff));
  }

  #[test]
  fn only_plain_ssh_aliases_are_hosts() {
    let accepts = |alias: &str| JobSource::new(vec![alias.to_string()], "ssh".to_string()).is_ok();
    for alias in ["cluster-a", "gpu.cluster_2", "a"] {
      assert!(accepts(alias), "{alias}");
    }
    for alias in ["", "-cluster", "user@cluster", "cluster:22", "cluster a", "cluster/x", "a;b"] {
      assert!(!accepts(alias), "{alias:?}");
    }
  }

  #[test]
  fn a_long_log_is_items_each_within_the_writer_limit_and_keeps_its_last_lines() {
    let text: String = (0..2_000).map(|n| format!("line {n}\n")).collect();
    let items = log_chunks("1234567", "stdout", &text);
    assert_eq!(items.len(), MAX_LOG_ITEMS);
    let header = "job 1234567 stdout log, last lines:\n";
    assert!(items.iter().all(|item| item.starts_with(header)));
    assert!(items.iter().all(|item| item.chars().count() <= MAX_ITEM_CHARS));
    assert!(items.last().expect("an item").contains("line 1999"));
  }
}
