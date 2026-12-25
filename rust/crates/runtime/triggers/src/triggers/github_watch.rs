//! The `github_tests` watch kind: the wait for every test of one pull request or commit.
//!
//! Each read is judged alone, so the wait holds no verdict across reads: a pull request is judged at its newest head,
//! and an empty list, a failed read and a rate limit leave the target waiting. The reads go through
//! `charliebot_tasks::commit_tests` on the host's `gh`. What a target last read lives in memory for the wake's text,
//! and a restarted server reads again before it words a timeout.

use std::time::Duration;

use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_store::trigger_files::{GithubRef, PendingTrigger, WatchTarget};
use charliebot_tasks::commit_tests::{CommitTests, Read, read_commit_tests, read_pull};
use charliebot_tasks::github_api::EtagCache;
use charliebot_tasks::prompts::MAX_AGENT_MESSAGE_WEIGHTED_CHARS;
use charliebot_tasks::text_length::weighted_length;
use time::OffsetDateTime;
use tokio::time::{Instant, sleep};

use super::github_state::{GithubWatches, LastRead};
use super::model::{
  GithubWatch, TriggerCreateError, TriggerManager, WaitGroupOutcome, remaining_until,
};
use super::watch_targets::github_watch;

impl GithubWatches {
  /// Adds to a wake's message what its GitHub targets read: the failed tests with their links, and for a target that
  /// did not finish, its last good read. The message stays within the limit of a message to a session.
  pub(super) fn append_details(&self, trigger: &PendingTrigger, message: &mut String) {
    let last = self.lock();
    let mut lines = Vec::new();
    for target in trigger.watch_targets.iter().filter_map(github_watch) {
      let label = target.at.label(&target.repo);
      let Some(read) = last.get(&(trigger.id.clone(), label.clone())) else {
        lines.push(format!("No read of {label} succeeded."));
        continue;
      };
      if !read.done {
        lines.push(format!("Last good read: {}", read.summary));
      }
      if !read.failed.is_empty() {
        lines.push(format!("Failed tests of {label}:"));
        lines.extend(read.failed.iter().map(|test| match &test.url {
          Some(url) => format!("- {} {url}", test.name),
          None => format!("- {}", test.name),
        }));
      }
    }
    append_within(message, &lines, MAX_AGENT_MESSAGE_WEIGHTED_CHARS);
  }
}

/// Appends `lines` to `message` while it stays within `limit` weighted characters, and counts the lines left out.
fn append_within(message: &mut String, lines: &[String], limit: usize) {
  // Room for the closing line that names how many lines were left out.
  const TAIL: usize = 60;
  let mut length = weighted_length(message);
  for (index, line) in lines.iter().enumerate() {
    let added = weighted_length(line) + 1;
    let room = if index + 1 == lines.len() { limit } else { limit.saturating_sub(TAIL) };
    if length + added > room {
      message.push_str(&format!("\n({} more lines left out)", lines.len() - index));
      return;
    }
    message.push('\n');
    message.push_str(line);
    length += added;
  }
}

/// The summary of one read: the label, with the pull request's state, and the counts.
fn summary(label: &str, state: &str, tests: &CommitTests) -> String {
  let failed = tests.failed.len();
  let word = if failed == 0 { "failed" } else { "FAILED" };
  let mut counts = format!("{} passed / {failed} {word} / {} other", tests.passed, tests.other);
  if tests.unfinished > 0 {
    counts.push_str(&format!(" / {} unfinished", tests.unfinished));
  }
  if tests.open_runs > 0 {
    counts.push_str(&format!(" / {} workflow runs open", tests.open_runs));
  }
  format!("{label}{state}: {counts}")
}

impl TriggerManager {
  /// Refuses a registration whose repository, pull request or commit this host cannot read.
  pub(super) async fn verify_github_watches(
    &self,
    targets: &[WatchTarget],
  ) -> Result<(), TriggerCreateError> {
    let cache = EtagCache::default();
    for target in targets.iter().filter_map(github_watch) {
      if let Some(refusal) = target.at.refusal(&target.repo) {
        return Err(TriggerCreateError::Verify(refusal));
      }
      let label = target.at.label(&target.repo);
      match self.read_github(&cache, &target).await {
        Ok(Read::Value(_)) => {}
        Ok(Read::RateLimited { reset }) => {
          return Err(TriggerCreateError::Verify(format!(
            "cannot read {label}: GitHub's rate limit holds reads for {}s; register again then",
            seconds_until(reset)
          )));
        }
        Err(error) => {
          return Err(TriggerCreateError::Verify(format!(
            "cannot read {label} with this host's GitHub access: {error:#}"
          )));
        }
      }
    }
    Ok(())
  }

  /// One read of a target: what it showed, and whether the wait for it is over.
  async fn read_github(
    &self,
    cache: &EtagCache,
    target: &GithubWatch,
  ) -> anyhow::Result<Read<LastRead>> {
    let run = |args: Vec<String>| (self.github.run)(args);
    let repo = &target.repo;
    let label = target.at.label(repo);
    macro_rules! read {
      ($read:expr) => {
        match $read.await? {
          Read::Value(value) => value,
          Read::RateLimited { reset } => return Ok(Read::RateLimited { reset }),
        }
      };
    }
    let (state, tests, done) = match &target.at {
      GithubRef::Commit(sha) => {
        let tests = read!(read_commit_tests(&run, cache, repo, sha));
        let done = tests.finished();
        (String::new(), tests, done)
      }
      GithubRef::Pull(number) => {
        let pull = read!(read_pull(&run, cache, repo, *number));
        let tests = read!(read_commit_tests(&run, cache, repo, &pull.head));
        let mut latest = pull;
        let mut done = false;
        if latest.open && tests.finished() {
          // A head pushed while the lists were read leaves the old head's results judging nothing.
          let again = read!(read_pull(&run, cache, repo, *number));
          done = again.head == latest.head;
          latest = again;
        }
        let state = if latest.merged {
          " (merged)"
        } else if !latest.open {
          " (closed unmerged)"
        } else {
          ""
        };
        done |= !latest.open;
        (format!("{state} at {}", latest.head), tests, done)
      }
    };
    let summary = summary(&label, &state, &tests);
    Ok(Read::Value(LastRead { summary, failed: tests.failed, done }))
  }

  /// Reads every target each interval until all have finished or the deadline passes. A wait that reaches the deadline
  /// reads once more before it ends.
  pub(super) async fn wait_with_github(
    &self,
    trigger: &PendingTrigger,
    targets: &[GithubWatch],
  ) -> anyhow::Result<WaitGroupOutcome> {
    let cache = EtagCache::default();
    let mut remaining = targets.to_vec();
    let mut finished = Vec::new();
    loop {
      let last_read = remaining_until(trigger.fire_at).is_zero();
      let mut pause = self.github.interval;
      let mut waiting = Vec::new();
      for target in remaining {
        let label = target.at.label(&target.repo);
        match self.read_github(&cache, &target).await {
          Ok(Read::Value(read)) => {
            let done = read.done;
            if done {
              finished.push(read.summary.clone());
            }
            self.github.lock().insert((trigger.id.clone(), label), read);
            if done {
              continue;
            }
          }
          Ok(Read::RateLimited { reset }) => {
            pause = pause.max(Duration::from_secs(seconds_until(reset)));
          }
          Err(error) => {
            tracing::debug!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, watched = %label, %error, "github_watch_read_failed");
          }
        }
        waiting.push(target);
      }
      remaining = waiting;
      if remaining.is_empty() || last_read {
        break;
      }
      let deadline = Instant::now() + remaining_until(trigger.fire_at);
      sleep(pause.min(deadline - Instant::now())).await;
    }
    let renewable = remaining
      .into_iter()
      .map(|target| WatchTarget::GithubTests { repo: target.repo, at: target.at })
      .collect::<Vec<_>>();
    let still_alive = renewable.iter().map(super::target_labels::alive_label).collect();
    Ok(WaitGroupOutcome {
      finished,
      still_alive,
      held: Vec::new(),
      remote_ends: Vec::new(),
      renewable,
      watch_failed: false,
    })
  }
}

/// The whole seconds from now to the epoch second `reset`.
fn seconds_until(reset: i64) -> u64 {
  u64::try_from(reset - OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0)
}
