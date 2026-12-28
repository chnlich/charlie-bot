//! The taste-match checks in one session's history. A check is a `verify` child that the session delegated with the
//! `Scope: taste-match.` spec. Its page and its checked open forks come from that spec. Every read stays inside the
//! one session: the live store's cached view on a server caller, or the session's own files on a CLI caller.

use std::path::{Path, PathBuf};

use charliebot_core::config::sessions_dir_in;
use charliebot_core::event_types;
use charliebot_store::metadata::{TASK_TYPE_FIELD, TaskType};
use charliebot_store::{ChatEvent, Store, layout};
use charliebot_tasks::completion::RUN_REF_PREFIX;
use charliebot_tasks::task_spec_headings::SOURCE_FILES;
use serde_json::Value;

use crate::fork_tag::{self, Kind};

/// The scope line that marks a delegation as a taste-match check.
pub(crate) const SCOPE_LINE: &str = "Scope: taste-match.";

/// The run field a delegation event records for its first run.
const THREAD_FIELD: &str = "thread_id";

/// The report outcome of a child that finished its work.
pub const COMPLETED: &str = "completed";

/// A child's report of its delegation: how it ended, its summary, the run its `result_refs` names (a rerun's id differs
/// from the delegation's), and when it was recorded (RFC 3339, absent only on a report the store did not stamp).
#[derive(Debug, Clone)]
pub struct ChildReport {
  pub outcome: String,
  pub summary: String,
  pub run: Option<String>,
  pub timestamp: Option<String>,
}

/// One taste-match check that the session delegated: the child, its first run, the items its spec checked, and its
/// report once the child has reported.
#[derive(Debug, Clone)]
pub struct TasteCheck {
  pub child: String,
  pub run: Option<String>,
  /// The normalized question of each checked open fork, without its tag. `checked[k]` is the fork tagged `[F{k+1}]`.
  pub checked: Vec<String>,
  /// The normalized text of each checked settled line, without its tag. `settled[k]` is the line tagged `[S{k+1}]`.
  pub settled: Vec<String>,
  pub report: Option<ChildReport>,
}

impl TasteCheck {
  /// Whether the check's spec lists every one of the open forks `open` and every settled line `settled`.
  pub fn covers(&self, open: &[String], settled: &[String]) -> bool {
    open.iter().all(|question| self.checked.contains(question))
      && settled.iter().all(|line| self.settled.contains(line))
  }

  /// Whether the check's spec lists any of the open forks `open` or any settled line `settled`.
  pub fn lists_any(&self, open: &[String], settled: &[String]) -> bool {
    open.iter().any(|question| self.checked.contains(question))
      || settled.iter().any(|line| self.settled.contains(line))
  }

  /// The check's report when the child completed it.
  pub fn completed_report(&self) -> Option<&ChildReport> {
    self.report.as_ref().filter(|report| report.outcome == COMPLETED)
  }
}

/// Every delegation and child report in the session. The lineage check needs earlier reports because the newest
/// completed check may name a page from before its current fork list. The store path parses only these event types; a
/// CLI caller reads the session's files.
pub fn session_events(
  store: Option<&Store>,
  home: &Path,
  session_id: &str,
) -> anyhow::Result<Vec<Value>> {
  session_events_of(
    store,
    home,
    session_id,
    &[event_types::TASK_DELEGATED, event_types::CHILD_REPORT],
  )
}

/// The events of the named types in the session, in the session's order. The store path reads only those types; a CLI
/// caller reads the session's files.
pub fn session_events_of(
  store: Option<&Store>,
  home: &Path,
  session_id: &str,
  types: &[&str],
) -> anyhow::Result<Vec<Value>> {
  let events: Vec<Value> = match store {
    Some(store) => {
      store.chat_facts_of_types_sync(session_id, types)?.iter().map(ChatEvent::to_value).collect()
    }
    None => charliebot_store::session_history::read_session_history(
      &sessions_dir_in(home).join(session_id),
    )?
    .iter()
    .filter(|event| {
      event.get("type").and_then(ChatEvent::as_str).is_some_and(|kind| types.contains(&kind))
    })
    .map(ChatEvent::to_value)
    .collect(),
  };
  Ok(events)
}

/// The open-decision questions and the settled-line texts that a spec's `### Items Checked` section lists, each without
/// its tag and normalized. A listed item with no tag is an open decision.
fn checked_items(description: &str) -> (Vec<String>, Vec<String>) {
  let mut checked = Vec::new();
  let mut settled = Vec::new();
  for line in
    section(description, "### Items Checked").into_iter().filter_map(|line| line.strip_prefix("- "))
  {
    let item = normalize(fork_tag::strip_leading(line));
    match fork_tag::leading_kind(line) {
      Some(Kind::Settled) => settled.push(item),
      Some(Kind::Open) | None => checked.push(item),
    }
  }
  (checked, settled)
}

/// The taste-match checks of the page's lineage in `events`, oldest first, each with its child's report when one
/// exists. A withheld repeat of a completed check is not a check of its own.
pub fn lineage_checks(events: &[Value], page: &Path) -> Vec<TasteCheck> {
  let lineage = lineage_of(page);
  let mut checks: Vec<TasteCheck> = events
    .iter()
    .enumerate()
    .filter(|(_, event)| event_type(event) == Some(event_types::TASK_DELEGATED))
    .filter(|(_, event)| is_taste_match(event))
    .filter(|(_, event)| {
      event
        .get("description")
        .and_then(Value::as_str)
        .and_then(source_file)
        .is_some_and(|path| lineage_of(Path::new(&path)) == lineage)
    })
    .filter_map(|(index, event)| {
      let child = event.get(event_types::CHILD_SESSION_ID)?.as_str()?.to_owned();
      if completed_before(events, index, &child) {
        return None;
      }
      let description = event.get("description")?.as_str()?;
      let (checked, settled) = checked_items(description);
      Some(TasteCheck {
        child,
        run: event.get(THREAD_FIELD).and_then(Value::as_str).map(str::to_owned),
        checked,
        settled,
        report: None,
      })
    })
    .collect();
  for check in &mut checks {
    check.report = child_report(events, &check.child);
  }
  checks
}

/// The text with its whitespace runs collapsed to single spaces and its ends trimmed.
pub fn normalize(text: &str) -> String {
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn event_type(event: &Value) -> Option<&str> {
  event.get("type").and_then(Value::as_str)
}

/// Whether `child` completed in an event before `index`. A repeat delegation of a completed child starts no run, so it
/// cannot move a completed check to a later place in the lineage. The delegate route refuses such a repeat with 409 and
/// records no delegation; a session's history may still hold a repeat whose launch the launcher withheld (`launch
/// withheld: task <child> is completed`).
fn completed_before(events: &[Value], index: usize, child: &str) -> bool {
  events[..index].iter().any(|event| {
    event_type(event) == Some(event_types::CHILD_REPORT)
      && event.get(event_types::CHILD_SESSION_ID).and_then(Value::as_str) == Some(child)
      && event.get("outcome").and_then(Value::as_str) == Some(COMPLETED)
  })
}

fn is_taste_match(event: &Value) -> bool {
  let verify = event
    .get(event_types::DELEGATE_INVOCATION)
    .and_then(|invocation| invocation.get(TASK_TYPE_FIELD))
    .and_then(Value::as_str)
    == Some(TaskType::Verify.as_str());
  let scoped =
    event.get("description").and_then(Value::as_str).is_some_and(|text| text.contains(SCOPE_LINE));
  verify && scoped
}

/// The child's report in `events`: its latest completed report, else its latest report. A duplicate delegation's
/// `launch withheld` report (outcome `blocked`) recorded after the completed one never hides it.
fn child_report(events: &[Value], child: &str) -> Option<ChildReport> {
  let reports: Vec<&Value> = events
    .iter()
    .filter(|event| {
      event_type(event) == Some(event_types::CHILD_REPORT)
        && event.get(event_types::CHILD_SESSION_ID).and_then(Value::as_str) == Some(child)
    })
    .collect();
  let report = reports
    .iter()
    .rev()
    .find(|report| report.get("outcome").and_then(Value::as_str) == Some(COMPLETED))
    .or_else(|| reports.last())
    .copied()?;
  Some(ChildReport {
    outcome: report.get("outcome").and_then(Value::as_str).unwrap_or_default().to_owned(),
    summary: report.get("summary").and_then(Value::as_str).unwrap_or_default().to_owned(),
    run: report
      .get(event_types::RESULT_REFS)
      .and_then(Value::as_array)
      .into_iter()
      .flatten()
      .find_map(|reference| reference.as_str()?.strip_prefix(RUN_REF_PREFIX))
      .map(str::to_owned),
    timestamp: report.get("timestamp").and_then(Value::as_str).map(str::to_owned),
  })
}

/// The first path under a spec's `## Source Files` heading.
fn source_file(description: &str) -> Option<String> {
  section(description, &format!("## {SOURCE_FILES}"))
    .into_iter()
    .find_map(|line| line.strip_prefix("- "))
    .map(str::to_owned)
}

/// The lines under `heading`, up to the next heading, trimmed.
fn section<'a>(text: &'a str, heading: &str) -> Vec<&'a str> {
  let mut lines = Vec::new();
  let mut inside = false;
  for line in text.lines() {
    let line = line.trim();
    if inside && line.starts_with('#') {
      break;
    }
    if inside {
      lines.push(line);
    }
    if line == heading {
      inside = true;
    }
  }
  lines
}

/// The file stem of a page's lineage: its file stem without a trailing `_v<n>` version.
pub fn lineage_stem(page: &Path) -> Option<String> {
  lineage_of(page).map(|(_, stem)| stem)
}

/// A page's lineage: its directory and its file stem without a trailing `_v<n>` version.
fn lineage_of(page: &Path) -> Option<(PathBuf, String)> {
  let parent = page.parent()?.to_path_buf();
  let stem = page.file_stem()?.to_str()?;
  let base = match stem.rfind("_v") {
    Some(at)
      if !stem[at + 2..].is_empty() && stem[at + 2..].bytes().all(|byte| byte.is_ascii_digit()) =>
    {
      &stem[..at]
    }
    _ => stem,
  };
  Some((parent, base.to_owned()))
}

/// The run directory of a child's run, which holds the run's conclusion.
pub fn child_run_dir(home: &Path, child: &str, run: &str) -> PathBuf {
  layout::run_dir(&sessions_dir_in(home).join(child), run)
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  const PAGE: &str = "/synthetic/home/sessions/s1/plan_export_v1.html";

  fn delegation(child: &str, source: &str, checked: &[&str]) -> Value {
    let forks: String = checked.iter().map(|question| format!("- {question}\n")).collect();
    let description = format!(
      "# Taste check\n\nJudge the open decisions. Scope: taste-match.\n\n## Source Files\n- {source}\n\n## Required \
       Behavior\nNone.\n\n### Items Checked\n{forks}\n## Expected Outputs\n- (none)\n"
    );
    json!({
      "type": event_types::TASK_DELEGATED,
      "description": description,
      "child_session_id": child,
      "thread_id": format!("run-{child}"),
      "delegate_invocation": { "task_type": "verify" },
    })
  }

  fn report(child: &str, outcome: &str, summary: &str) -> Value {
    json!({
      "type": event_types::CHILD_REPORT,
      "child_session_id": child,
      "outcome": outcome,
      "summary": summary,
    })
  }

  #[test]
  fn a_completed_check_of_the_lineage_is_found_with_its_checked_forks() {
    let events = vec![
      delegation("c1", PAGE, &["Which store?", "Which label?"]),
      report("c1", COMPLETED, "RESULT: clean"),
    ];
    let checks =
      lineage_checks(&events, Path::new("/synthetic/home/sessions/s1/plan_export_v2.html"));
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].checked, vec!["Which store?", "Which label?"]);
    assert_eq!(checks[0].completed_report().map(|r| r.summary.as_str()), Some("RESULT: clean"));
    assert_eq!(checks[0].run.as_deref(), Some("run-c1"));
  }

  #[test]
  fn a_check_of_another_page_is_not_in_the_lineage() {
    let events = vec![delegation("c1", "/synthetic/home/sessions/s1/debug_other_v1.html", &["Q"])];
    assert!(lineage_checks(&events, Path::new(PAGE)).is_empty());
  }

  #[test]
  fn a_delegation_without_the_scope_line_is_not_a_taste_check() {
    let mut event = delegation("c1", PAGE, &["Q"]);
    event["description"] =
      json!("## Source Files\n- /synthetic/home/sessions/s1/plan_export_v1.html\n");
    assert!(lineage_checks(&[event], Path::new(PAGE)).is_empty());
  }

  #[test]
  fn a_failed_check_has_no_completed_report() {
    let failed = vec![delegation("c1", PAGE, &["Q"]), report("c1", "failed", "")];
    assert!(lineage_checks(&failed, Path::new(PAGE))[0].completed_report().is_none());
  }

  #[test]
  fn a_check_lists_only_the_items_its_spec_names() {
    let running = vec![delegation("c2", PAGE, &["Q", "R"])];
    let check = &lineage_checks(&running, Path::new(PAGE))[0];
    assert!(check.lists_any(&["Q".to_owned()], &[]));
    assert!(!check.lists_any(&["S".to_owned()], &["T".to_owned()]));
  }

  #[test]
  fn the_lineage_drops_only_a_trailing_version() {
    assert_eq!(
      lineage_of(Path::new("/a/plan_x_v12.html")),
      lineage_of(Path::new("/a/plan_x.html"))
    );
    assert_ne!(lineage_of(Path::new("/a/plan_x_vx.html")), lineage_of(Path::new("/a/plan_x.html")));
  }

  #[test]
  fn tagged_and_legacy_delegations_parse_to_the_same_checked_forks() {
    let both = ["Which store?".to_owned(), "Which label?".to_owned()];
    let tagged = lineage_checks(
      &[delegation("c1", PAGE, &["[F1] Which store?", "[F2] Which label?"])],
      Path::new(PAGE),
    );
    let legacy =
      lineage_checks(&[delegation("c1", PAGE, &["Which store?", "Which label?"])], Path::new(PAGE));

    assert_eq!(tagged[0].checked, both);
    assert_eq!(tagged[0].checked, legacy[0].checked);
    assert!(tagged[0].covers(&both, &[]) && legacy[0].covers(&both, &[]));
  }

  #[test]
  fn a_tag_is_stripped_before_a_long_cjk_question_is_normalized() {
    let question = "[F1]   是否把导出任务迁移到区域性存储，并保留回退路径？";
    let checks = lineage_checks(&[delegation("c1", PAGE, &[question])], Path::new(PAGE));

    assert_eq!(checks[0].checked, vec!["是否把导出任务迁移到区域性存储，并保留回退路径？"]);
  }

  #[test]
  fn normalize_collapses_whitespace() {
    assert_eq!(normalize("  a \n  b\tc "), "a b c");
  }

  #[test]
  fn a_withheld_duplicate_after_a_completed_report_does_not_hide_it() {
    let events = vec![
      delegation("c1", PAGE, &["Q"]),
      report("c1", COMPLETED, "RESULT: clean"),
      report("c1", "blocked", "launch withheld: task c1 is completed"),
    ];

    let checks = lineage_checks(&events, Path::new(PAGE));

    assert_eq!(checks[0].completed_report().map(|r| r.summary.as_str()), Some("RESULT: clean"));
  }

  #[test]
  fn a_withheld_report_stands_when_the_child_never_completed() {
    let events = vec![
      delegation("c1", PAGE, &["Q"]),
      report("c1", "blocked", "launch withheld: stop requested"),
    ];

    let checks = lineage_checks(&events, Path::new(PAGE));

    assert_eq!(checks[0].report.as_ref().map(|r| r.outcome.as_str()), Some("blocked"));
    assert!(checks[0].completed_report().is_none());
  }
}
