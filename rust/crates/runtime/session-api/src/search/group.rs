//! The title groups of a search: the sessions whose name holds the query, and for `find` whose goal holds it.
//!
//! The title phase and the full answer take their title rows from this one function, so the rows, their order and
//! their cap are one definition. The module is a leaf: it reads no search state, only the corpus its caller passes.

use std::cmp::Reverse;
use std::sync::{Arc, OnceLock};

use charliebot_core::event_types::WEB_STATUS;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::task_goal::goal_of_task;
use serde_json::Value;

/// The title group of `needle` over `all`: the rows whose lowercase name (`lowered_names`, one entry per row) holds
/// it, newest first and capped at `limit`. Rows with equal times keep their corpus order.
pub(super) fn title_group(
  all: &[Arc<SessionMetadata>],
  lowered_names: &[String],
  needle: &str,
  limit: usize,
) -> Vec<usize> {
  let mut rows: Vec<usize> =
    (0..all.len()).filter(|row| lowered_names[*row].contains(needle)).collect();
  rows.sort_by_key(|row| Reverse(all[*row].updated_at));
  rows.truncate(limit);
  rows
}

/// Which title group a search takes, and so what its body group is measured against.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
  /// The sidebar: name matches take the first slots and the body matches fill the rest of the cap.
  Sidebar,
  /// `find`: name and goal matches are left out of the body group, which has the whole cap. The answer holds the body
  /// rows alone and stays out of the match memo, whose entries are the sidebar's answers.
  Find,
}

impl Scope {
  /// The corpus rows that match by title, whose chat files the sweep does not read.
  pub(super) fn title_rows(
    self,
    all: &[Arc<SessionMetadata>],
    lowered_names: &[String],
    goals: &OnceLock<Vec<Vec<String>>>,
    needle: &str,
    limit: usize,
  ) -> Vec<usize> {
    match self {
      Scope::Sidebar => title_group(all, lowered_names, needle, limit),
      Scope::Find => name_and_goal_group(all, lowered_names, goals, needle),
    }
  }

  /// The title rows the answer lists ahead of its body rows.
  pub(super) fn listed<'a>(
    self,
    title_rows: &[usize],
    all: &'a [Arc<SessionMetadata>],
  ) -> Vec<&'a Arc<SessionMetadata>> {
    match self {
      Scope::Sidebar => title_rows.iter().map(|row| &all[*row]).collect(),
      Scope::Find => Vec::new(),
    }
  }
}

/// The goals a session states: the one on its status, then the one in its task.
pub(crate) fn goals(meta: &SessionMetadata) -> impl Iterator<Item = String> {
  let status = meta
    .extra
    .get(WEB_STATUS)
    .and_then(|status| status.get("goal"))
    .and_then(Value::as_str)
    .map(str::to_string);
  status.into_iter().chain(goal_of_task(meta.task.as_ref()))
}

/// Whether `text` holds `needle`, which is lowercase already.
pub(crate) fn holds(text: &str, needle: &str) -> bool {
  text.to_lowercase().contains(needle)
}

/// Each row's goals, lowercased.
fn lowered_goals(all: &[Arc<SessionMetadata>]) -> Vec<Vec<String>> {
  all.iter().map(|meta| goals(meta).map(|goal| goal.to_lowercase()).collect()).collect()
}

/// `find`'s title group: the rows of `all` whose name holds `needle`, newest first, then those where only a goal does,
/// newest first. `goals` keeps the corpus's lowercased goals for the next call.
pub(crate) fn name_and_goal_group(
  all: &[Arc<SessionMetadata>],
  lowered_names: &[String],
  goals: &OnceLock<Vec<Vec<String>>>,
  needle: &str,
) -> Vec<usize> {
  let lowered_goals = goals.get_or_init(|| lowered_goals(all));
  let mut rows: Vec<(bool, usize)> = (0..all.len())
    .filter_map(|row| {
      if lowered_names[row].contains(needle) {
        Some((false, row))
      } else {
        lowered_goals[row].iter().any(|goal| goal.contains(needle)).then_some((true, row))
      }
    })
    .collect();
  rows.sort_by_key(|(goal_only, row)| (*goal_only, Reverse(all[*row].updated_at)));
  rows.into_iter().map(|(_, row)| row).collect()
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, OnceLock};

  use charliebot_store::metadata::SessionMetadata;

  use super::*;

  #[test]
  fn name_matches_rank_above_status_goal_and_task_goal_matches() {
    let row = |name: &str, extra: &str| {
      let text = format!(r#"{{"name": "{name}", "profile": "manager"{extra}}}"#);
      Arc::new(SessionMetadata::from_json(&text, None).unwrap())
    };
    let all = [
      row(
        "status",
        r#", "web_status": {"goal": "Ship ZQX today"}, "updated_at": "2026-02-02T00:00:00Z""#,
      ),
      row("zqx", r#", "updated_at": "2026-01-01T00:00:00Z""#),
      row(
        "task",
        r###", "task": {"goal": "## Goal\nFix zqx"}, "updated_at": "2026-01-02T00:00:00Z""###,
      ),
      row("context", r###", "task": {"goal": "## Goal\nother\n## Context\nzqx"}"###),
    ];
    let names: Vec<String> = all.iter().map(|meta| meta.name.to_lowercase()).collect();
    assert_eq!(name_and_goal_group(&all, &names, &OnceLock::new(), "zqx"), [1, 0, 2]);
  }
}
