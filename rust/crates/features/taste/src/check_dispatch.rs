//! The taste-match dispatch: starts a read-only `verify` child that judges a page's open decisions against the taste
//! table, or reuses a check of this session that already covers them. The child's task is the shared spec template
//! with the page and its open decisions filled in.

use std::path::Path;

use anyhow::{Context, anyhow};
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::SESSION_ID;
use charliebot_core::{event_types, paths, text_repr, timefmt};
use charliebot_registry::taste_hooks::PageForksSource;
use charliebot_store::metadata::{TASK_TYPE_FIELD, TaskType};
use charliebot_tasks::routes as task_routes;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::{check_history, delivery_gate, fork_tag};

/// The spec template, read from the repository.
const SPEC_PATH: &str = "skills/file-server/taste_check_spec.md";

/// The template's placeholders: the page's canonical path and the bulleted open decisions.
const PAGE_PLACEHOLDER: &str = "{page}";
const OPEN_FORKS_PLACEHOLDER: &str = "{open_forks_list}";

/// Starts the taste-match check of `page` for the manager session `session_id`, or reuses a check of this session that
/// covers every open decision of the page. Returns the line that says which.
pub fn spawn(
  source: &dyn PageForksSource,
  repo_root: &Path,
  home: &Path,
  session_id: &str,
  page: &Path,
) -> anyhow::Result<String> {
  let questions = source.page_forks_reader()?.open_fork_questions(page)?;
  let events = check_history::session_events(None, home, session_id)?;
  if let Some(check) = reusable_check(home, &events, page, &questions)? {
    return Ok(format!("taste check reused: session {}\n", check.child));
  }
  let description = render_spec(repo_root, page, &questions)?;
  let bytes = std::fs::read(page).with_context(|| format!("could not read {}", page.display()))?;
  let digest = text_repr::sha256_bytes_hex(&bytes);
  let timestamp = format!("{}Z", timefmt::compact_utc(OffsetDateTime::now_utc()));
  let stem = check_history::lineage_stem(page).context("the page has no lineage stem")?;
  let request_id = format!("taste-check:{session_id}:{stem}:{}:{timestamp}", &digest[..12]);
  let payload = json!({
    (SESSION_ID): session_id,
    (task_routes::DELEGATE_DESCRIPTION_FIELD): description,
    (TASK_TYPE_FIELD): TaskType::Verify.as_str(),
    (event_types::REQUEST_ID): request_id,
  });
  let readback_home = home.to_path_buf();
  let readback_parent = session_id.to_string();
  let readback_description = description.clone();
  let readback_request_id = request_id.clone();
  let readback = move || {
    Ok(charliebot_store::task_child::find_local_task_child(
      &readback_home,
      &readback_parent,
      &readback_description,
      Some(TaskType::Verify.as_str()),
      Some(&readback_request_id),
    ))
  };
  let result = client::post(task_routes::DELEGATE_PATH, payload, Some(Box::new(readback)), &[]).map_err(cli_error)?;
  let child = result
    .get("session_id")
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("the delegate response carries no session_id"))?;
  let run = result
    .get(event_types::RUN_ID)
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("the delegate response carries no run_id"))?;
  Ok(format!("taste check started: session {child} run {run}\n"))
}

/// The newest check of the page's lineage that is running or completed and whose spec covers every open decision, when
/// it can be reused. A failed check is never reused. A running check is reused. A completed check is reused only when
/// its report is usable, so a report the gate cannot judge leads to a fresh check instead of a refusal loop.
pub(crate) fn reusable_check(
  home: &Path,
  events: &[serde_json::Value],
  page: &Path,
  questions: &[String],
) -> anyhow::Result<Option<check_history::TasteCheck>> {
  let Some(check) = check_history::lineage_checks(events, page)
    .into_iter()
    .rev()
    .find(|check| check.reusable() && check.covers(questions))
  else {
    return Ok(None);
  };
  let Some(report) = check.completed_report() else {
    return Ok(Some(check));
  };
  let usable = delivery_gate::usable_verdicts(home, &check, report)?.is_ok();
  Ok(usable.then_some(check))
}

/// The spec of the page's taste-match check: the template with the page's path and its open decisions filled in. Each
/// open decision is listed under its fork tag, `[F1]` for the first, in the order the page lists them.
fn render_spec(repo_root: &Path, page: &Path, questions: &[String]) -> anyhow::Result<String> {
  let path = repo_root.join(SPEC_PATH);
  let template = std::fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))?;
  let forks = questions
    .iter()
    .enumerate()
    .map(|(index, question)| format!("- {} {question}", fork_tag::tag(index + 1)))
    .collect::<Vec<_>>()
    .join("\n");
  Ok(template.replace(PAGE_PLACEHOLDER, &paths::display(page)).replace(OPEN_FORKS_PLACEHOLDER, &forks))
}

fn cli_error(exit: CliExit) -> anyhow::Error {
  anyhow!("{}", exit.body)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_spec_takes_the_canonical_page_and_the_open_decisions() {
    let repo = tempfile::tempdir().unwrap();
    let spec_dir = repo.path().join("skills/file-server");
    std::fs::create_dir_all(&spec_dir).unwrap();
    std::fs::write(
      spec_dir.join("taste_check_spec.md"),
      "## Source Files\n- {page}\n### Open Forks Checked\n{open_forks_list}\n## Expected Outputs\n- (none)\n",
    )
    .unwrap();
    let page = Path::new("/synthetic/home/sessions/s1/plan_export_v1.html");
    let questions = vec!["Which store?".to_owned(), "Which label?".to_owned()];
    let spec = render_spec(repo.path(), page, &questions).unwrap();
    assert!(spec.contains("- /synthetic/home/sessions/s1/plan_export_v1.html"));
    assert!(spec.contains("### Open Forks Checked\n- [F1] Which store?\n- [F2] Which label?\n## Expected"));
    assert!(!spec.contains("{page}") && !spec.contains("{open_forks_list}"));
  }
}

#[cfg(test)]
mod reuse_tests {
  use super::*;
  use crate::check_history::session_events;
  use crate::test_support::{Home, SESSION, delegation, report};

  const BOTH: [&str; 2] = ["Which store?", "Which label?"];

  /// The child of the newest check of the page that can be reused for the open decisions `questions`, read from the
  /// home's chat events.
  fn reuse(home: &Home, page: &Path, questions: &[&str]) -> Option<String> {
    let events = session_events(None, home.path(), SESSION).expect("the history reads");
    let questions: Vec<String> = questions.iter().map(|question| (*question).to_owned()).collect();
    reusable_check(home.path(), &events, page, &questions).expect("the reuse check reads").map(|check| check.child)
  }

  #[test]
  fn a_running_check_covering_every_open_decision_is_reused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"])]);

    assert_eq!(reuse(&home, &page, &["Which store?"]).as_deref(), Some("c1"));
  }

  #[test]
  fn a_failed_check_is_not_reused_and_a_partial_check_is_not_reused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    home.events(SESSION, &[delegation("c1", &page, &BOTH), report("c1", "failed", "")]);

    assert_eq!(reuse(&home, &page, &BOTH), None);

    home.events(SESSION, &[delegation("c2", &page, &["Which store?"])]);
    assert_eq!(reuse(&home, &page, &BOTH), None);
  }

  #[test]
  fn a_completed_check_with_a_usable_report_is_reused_even_when_it_holds_findings() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    let findings = "mismatch | [F1] Which store? | omitted-taste; T1 | a precedent applies\n\
                    confirmed | [F2] Which label? | uncovered; none | no precedent matches\n\
                    RESULT: 1 mismatch (0 approval)";
    home.events(SESSION, &[delegation("c1", &page, &BOTH), report("c1", "completed", findings)]);

    assert_eq!(reuse(&home, &page, &BOTH).as_deref(), Some("c1"));
  }

  #[test]
  fn a_completed_check_whose_report_fails_verdict_to_question_matching_is_not_reused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    let paraphrased = "confirmed | Which store, the export one? | uncovered; none | no precedent\n\
                       confirmed | Which label? | uncovered; none | no precedent\n\
                       RESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &BOTH), report("c1", "completed", paraphrased)]);

    assert_eq!(reuse(&home, &page, &BOTH), None);
  }

  #[test]
  fn a_completed_check_whose_report_is_unparseable_is_not_reused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    let unparseable = "confirmed | [F1] Which store? | uncovered | no precedent\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &BOTH), report("c1", "completed", unparseable)]);

    assert_eq!(reuse(&home, &page, &BOTH), None);
  }

  #[test]
  fn a_completed_check_with_no_report_text_is_not_reused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    home.events(SESSION, &[delegation("c1", &page, &BOTH), report("c1", "completed", "")]);

    assert_eq!(reuse(&home, &page, &BOTH), None);
  }
}
