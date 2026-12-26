//! The causes that stop several tasks. A task is blocked when a run conclusion of it declares a blocker, a worker's
//! report and a reviewer's verdict alike. One model call groups the blockers by cause, and a cause becomes a row when
//! it stopped [`TASKS_PER_CAUSE`] or more tasks.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use charliebot_compat::host_auth_page::PAGE_PATH;
use charliebot_store::run_conclusion::{
  CONCLUSION_FILE_NAME, FINDINGS_FILE_NAME, REPORT_FILE_NAME, read_run_conclusion,
};
use charliebot_tasks::worker_blocker;
use jiff::Timestamp;
use serde::Deserialize;

use crate::example::anchor;
use crate::judge::JudgeError;
use crate::redact::redact;
use crate::row::{CollectedSignature, EXAMPLE_LIMIT, Source};
use crate::signature::normalize;

/// The stopped tasks that make a cause a row.
pub(crate) const TASKS_PER_CAUSE: usize = 3;
/// The characters of one blocker that the grouping call reads.
const ACTION_CHARS: usize = 600;
/// The signature of the row that a failed grouping call leaves.
pub(crate) const GROUPING_FAILED_SIGNATURE: &str = "blocker:grouping-failed";

/// One blocked task: the newest blocker that a run of it declared inside the window.
#[derive(Clone, Debug)]
pub struct BlockedTask {
  pub session_id: String,
  pub run_id: String,
  pub ended_at: Timestamp,
  /// The redacted text after `BLOCKED:`.
  pub action: String,
}

/// The blocked action that the conclusion of the run in `run_dir` declares.
pub(crate) fn run_blocker(run_dir: &Path) -> Result<Option<String>> {
  // The report files rank first, as in `read_run_conclusion`. The kept conclusion comes next, so an ended run's events
  // log is not read again.
  let written =
    [REPORT_FILE_NAME, FINDINGS_FILE_NAME].iter().any(|name| run_dir.join(name).is_file());
  let kept = run_dir.join(CONCLUSION_FILE_NAME);
  let conclusion = if !written && kept.is_file() {
    Some(fs::read_to_string(&kept).with_context(|| format!("reading {}", kept.display()))?)
  } else {
    read_run_conclusion(run_dir)?
  };
  let action = conclusion
    .as_deref()
    .and_then(|text| {
      let verdict = text
        .strip_prefix("review run ")
        .and_then(|report| report.split_once("\n\nReview verdict:\n"))
        .map_or(text, |(_, verdict)| verdict);
      worker_blocker::declared_blocker(verdict)
    })
    .filter(|action| !waits_for_login(action));
  Ok(action.map(|action| redact(action).chars().take(ACTION_CHARS).collect()))
}

/// Whether the blocker only waits for the task's own login: its first paragraph sends the user to the login page and
/// asks for no `sudo` approval. Such a wait is no shared cause.
fn waits_for_login(action: &str) -> bool {
  let first = action.split("\n\n").next().unwrap_or_default();
  first.contains(PAGE_PATH) && !first.contains("sudo")
}

/// Keep the newest blocker of each task.
pub(crate) fn keep_newest(tasks: &mut BTreeMap<String, BlockedTask>, task: BlockedTask) {
  if tasks.get(&task.session_id).is_none_or(|kept| kept.ended_at < task.ended_at) {
    tasks.insert(task.session_id.clone(), task);
  }
}

/// The grouping call's user prompt: one numbered blocker per task.
pub fn grouping_prompt(tasks: &[BlockedTask]) -> String {
  tasks
    .iter()
    .enumerate()
    .map(|(index, task)| format!("### {}\n{}\n\n", index + 1, task.action.trim()))
    .collect()
}

#[derive(Debug, Deserialize)]
struct Grouping {
  groups: Vec<Cause>,
}

#[derive(Debug, Deserialize)]
struct Cause {
  cause: String,
  members: Vec<usize>,
}

/// The rows of a grouping answer over `tasks`: each cause with [`TASKS_PER_CAUSE`] or more of them.
pub(crate) fn cause_rows(
  tasks: &[BlockedTask],
  answer: &str,
) -> Result<Vec<CollectedSignature>, JudgeError> {
  let grouping: Grouping = serde_json::from_str(answer).map_err(|error| {
    JudgeError::Response(format!("the grouping answer is not the schema ({error}): {answer}"))
  })?;
  let mut rows: Vec<CollectedSignature> = Vec::new();
  for group in grouping.groups {
    let numbers: BTreeSet<usize> = group.members.into_iter().collect();
    let mut members = Vec::with_capacity(numbers.len());
    for number in numbers {
      let member = number.checked_sub(1).and_then(|index| tasks.get(index)).ok_or_else(|| {
        JudgeError::Response(format!("the grouping answer names no blocker {number}: {answer}"))
      })?;
      members.push(member);
    }
    if members.len() < TASKS_PER_CAUSE {
      continue;
    }
    members.sort_by_key(|member| Reverse(member.ended_at));
    let cause = normalize(group.cause.trim());
    let mut row =
      CollectedSignature::new(format!("blocker:{cause}"), Source::Blocker, "blocked task");
    row.count = members.len();
    row.example_error = anchor(&format!("{} tasks stopped: {}", row.count, members[0].action));
    row.context = format!(
      "Cause shared by {} stopped tasks: {cause}\n{}",
      row.count,
      grouping_prompt(
        &members.iter().take(TASKS_PER_CAUSE).map(|&m| m.clone()).collect::<Vec<_>>()
      )
    );
    row.cause_line = cause;
    row.examples = members.iter().take(EXAMPLE_LIMIT).map(|member| member.run_id.clone()).collect();
    rows.push(row);
  }
  Ok(rows)
}

/// The row of a grouping call that failed, so the blocked tasks are never silently left out.
pub(crate) fn grouping_failed_row(tasks: &[BlockedTask]) -> CollectedSignature {
  let mut row =
    CollectedSignature::new(GROUPING_FAILED_SIGNATURE.to_string(), Source::Blocker, "blocked task");
  row.count = tasks.len();
  row.example_error = format!("{} blocked tasks were not grouped by cause", tasks.len());
  row.examples = tasks.iter().take(EXAMPLE_LIMIT).map(|task| task.run_id.clone()).collect();
  row
}
