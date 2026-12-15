//! The taste-match dispatch: starts a read-only `verify` child that judges a page's open decisions and settled lines
//! against the taste table and the earlier answers, or reuses a check of this session that already covers them. The
//! child's task is the shared spec template with the page, its items and the earlier answers filled in.

use std::path::Path;

use anyhow::{Context, anyhow};
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::SESSION_ID;
use charliebot_core::{event_types, paths, text_repr, timefmt};
use charliebot_services::taste_hooks::PageForksSource;
use charliebot_store::metadata::{TASK_TYPE_FIELD, TaskType};
use charliebot_tasks::routes as task_routes;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::check_history::{self, ChildReport};
use crate::delivery_gate;
use crate::fork_tag::{self, Kind};
use crate::line_answers::{self, EarlierAnswer};

/// The spec template, read from the repository.
const SPEC_PATH: &str = "skills/file-server/taste_check_spec.md";

/// The template's placeholders: the page's canonical path, the bulleted items (open decisions, then settled lines), and
/// the bulleted earlier answers.
const PAGE_PLACEHOLDER: &str = "{page}";
const ITEMS_PLACEHOLDER: &str = "{items_list}";
const EARLIER_ANSWERS_PLACEHOLDER: &str = "{earlier_answers}";

/// Starts the taste-match check of `page` for the manager session `session_id`, or reuses a check of this session that
/// covers every open decision and settled line of the page. Returns the line that says which.
pub fn spawn(
  source: &dyn PageForksSource,
  repo_root: &Path,
  home: &Path,
  session_id: &str,
  page: &Path,
) -> anyhow::Result<String> {
  let reader = source.page_forks_reader()?;
  let open = reader.open_fork_questions(page)?;
  let settled = reader.settled_lines(page)?;
  let events = check_history::session_events(None, home, session_id)?;
  if let Some(check) = reusable_check(home, &events, page, &open, &settled)? {
    return Ok(format!("taste check reused: session {}\n", check.child));
  }
  let earlier = line_answers::earlier_answers(source, home, session_id)?;
  let description = render_spec(repo_root, page, &open, &settled, &earlier)?;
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

/// The newest check of the page's lineage that is running or completed and whose spec covers every open decision and
/// settled line, when it can be reused. A failed check is never reused. A running check is reused. A completed check is
/// reused only when its report is usable, so a report the gate cannot judge leads to a fresh check instead of a refusal
/// loop. A completed check is also not reused when the page changed after its report and the gate still holds the page
/// back on its verdicts, because a fresh check must judge the page as it now stands.
pub(crate) fn reusable_check(
  home: &Path,
  events: &[serde_json::Value],
  page: &Path,
  open: &[String],
  settled: &[String],
) -> anyhow::Result<Option<check_history::TasteCheck>> {
  let Some(check) = check_history::lineage_checks(events, page)
    .into_iter()
    .rev()
    .find(|check| check.reusable() && check.covers(open, settled))
  else {
    return Ok(None);
  };
  let Some(report) = check.completed_report() else {
    return Ok(Some(check));
  };
  let Ok(verdicts) = delivery_gate::usable_verdicts(home, &check, report)? else {
    return Ok(None);
  };
  if edited_after(page, report)? && delivery_gate::verdicts_hold_page(home, page, &check, &verdicts, open, settled)? {
    return Ok(None);
  }
  Ok(Some(check))
}

/// Whether the page's modification time is later than the completed report's timestamp.
fn edited_after(page: &Path, report: &ChildReport) -> anyhow::Result<bool> {
  let stamp = report.timestamp.as_deref().context("the completed taste-match report carries no timestamp")?;
  let recorded = OffsetDateTime::parse(stamp, &Rfc3339)
    .with_context(|| format!("the completed taste-match report's timestamp is not RFC 3339: {stamp}"))?;
  let modified = std::fs::metadata(page)
    .with_context(|| format!("could not read {}", page.display()))?
    .modified()
    .with_context(|| format!("could not read the modification time of {}", page.display()))?;
  Ok(OffsetDateTime::from(modified) > recorded)
}

/// The spec of the page's taste-match check: the template with the page's path, its items and the earlier answers
/// filled in. Each open decision is listed under its fork tag `[F1]` for the first, then each settled line under `[S1]`,
/// in the order the page lists them. Each earlier answer is listed as `A1`, `A2`, and so on, with the page it was given on.
fn render_spec(
  repo_root: &Path,
  page: &Path,
  open: &[String],
  settled: &[String],
  earlier: &[EarlierAnswer],
) -> anyhow::Result<String> {
  let path = repo_root.join(SPEC_PATH);
  let template = std::fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))?;
  let open_items = open.iter().enumerate().map(|(index, question)| (Kind::Open, index, question));
  let settled_items = settled.iter().enumerate().map(|(index, line)| (Kind::Settled, index, line));
  let items = open_items
    .chain(settled_items)
    .map(|(kind, index, text)| format!("- {} {text}", fork_tag::tag(kind, index + 1)))
    .collect::<Vec<_>>()
    .join("\n");
  let answers = if earlier.is_empty() {
    "none".to_owned()
  } else {
    earlier
      .iter()
      .enumerate()
      .map(|(index, answer)| {
        format!("- A{} {} -> {} ({})", index + 1, answer.question, answer.answer, paths::display(&answer.page))
      })
      .collect::<Vec<_>>()
      .join("\n")
  };
  Ok(
    template
      .replace(PAGE_PLACEHOLDER, &paths::display(page))
      .replace(ITEMS_PLACEHOLDER, &items)
      .replace(EARLIER_ANSWERS_PLACEHOLDER, &answers),
  )
}

fn cli_error(exit: CliExit) -> anyhow::Error {
  anyhow!("{}", exit.body)
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;

  #[test]
  fn the_spec_takes_the_canonical_page_its_items_and_the_earlier_answers() {
    let repo = tempfile::tempdir().unwrap();
    let spec_dir = repo.path().join("skills/file-server");
    std::fs::create_dir_all(&spec_dir).unwrap();
    std::fs::write(
      spec_dir.join("taste_check_spec.md"),
      "## Source Files\n- {page}\n### Items Checked\n{items_list}\n### Earlier Answers\n{earlier_answers}\n## Expected \
       Outputs\n- (none)\n",
    )
    .unwrap();
    let page = Path::new("/synthetic/home/sessions/s1/plan_export_v1.html");
    let open = vec!["Which store?".to_owned(), "Which label?".to_owned()];
    let settled = vec!["Which cache? yes".to_owned()];
    let earlier = vec![EarlierAnswer {
      question: "Where do logs go?".to_owned(),
      answer: "stdout".to_owned(),
      page: PathBuf::from("/synthetic/home/sessions/s0/plan_export_v0.html"),
    }];
    let spec = render_spec(repo.path(), page, &open, &settled, &earlier).unwrap();
    assert!(spec.contains("- /synthetic/home/sessions/s1/plan_export_v1.html"));
    assert!(spec.contains(
      "### Items Checked\n- [F1] Which store?\n- [F2] Which label?\n- [S1] Which cache? yes\n### Earlier Answers\n- A1 \
       Where do logs go? -> stdout (/synthetic/home/sessions/s0/plan_export_v0.html)\n## Expected"
    ));
    assert!(!spec.contains("{page}") && !spec.contains("{items_list}") && !spec.contains("{earlier_answers}"));
    let none = render_spec(repo.path(), page, &open, &settled, &[]).unwrap();
    assert!(none.contains("### Earlier Answers\nnone\n## Expected"));
  }
}

#[cfg(test)]
mod reuse_tests {
  use super::*;
  use crate::check_history::session_events;
  use crate::test_support::{Home, SESSION, active_row, delegation, report, report_at};

  const BOTH: [&str; 2] = ["Which store?", "Which label?"];

  /// A report recorded before any page the tests write, so a page written after the report counts as edited after it.
  const BEFORE_THE_PAGE: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

  /// The child of the newest check of the page that can be reused for the open decisions `questions` and no settled
  /// line, read from the home's chat events.
  fn reuse(home: &Home, page: &Path, questions: &[&str]) -> Option<String> {
    reuse_items(home, page, questions, &[])
  }

  /// The child of the newest check of the page that can be reused for the open decisions `open` and the settled lines
  /// `settled`, read from the home's chat events.
  fn reuse_items(home: &Home, page: &Path, open: &[&str], settled: &[&str]) -> Option<String> {
    let events = session_events(None, home.path(), SESSION).expect("the history reads");
    let open: Vec<String> = open.iter().map(|question| (*question).to_owned()).collect();
    let settled: Vec<String> = settled.iter().map(|line| (*line).to_owned()).collect();
    reusable_check(home.path(), &events, page, &open, &settled).expect("the reuse check reads").map(|check| check.child)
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

  #[test]
  fn a_completed_check_holding_a_settled_decision_is_not_reused_after_the_page_is_edited() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick, reworded.</p>", &["Which store?"]);
    let settled =
      "mismatch | [F1] Which store? | settled-by-taste; T1 | an active row answers it\nRESULT: 1 mismatch (0 approval)";
    home.events(
      SESSION,
      &[delegation("c1", &page, &["Which store?"]), report_at("c1", "completed", settled, BEFORE_THE_PAGE)],
    );

    assert_eq!(reuse(&home, &page, &["Which store?"]), None);
  }

  #[test]
  fn a_completed_check_whose_omission_the_edited_page_now_cites_is_reused() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick, as T1 decided.</p>", &["Which store?"]);
    let omitted =
      "mismatch | [F1] Which store? | omitted-taste; T1 | a precedent applies\nRESULT: 1 mismatch (0 approval)";
    home.events(
      SESSION,
      &[delegation("c1", &page, &["Which store?"]), report_at("c1", "completed", omitted, BEFORE_THE_PAGE)],
    );

    assert_eq!(reuse(&home, &page, &["Which store?"]).as_deref(), Some("c1"));
  }

  #[test]
  fn a_check_that_does_not_list_a_settled_line_is_not_reused() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.settle(&page, &["Which label? yes"]);
    let open_only = "confirmed | [F1] Which store? | uncovered; none | no precedent\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", open_only)]);

    assert_eq!(reuse_items(&home, &page, &["Which store?"], &["Which label? yes"]), None);
    assert_eq!(reuse(&home, &page, &["Which store?"]).as_deref(), Some("c1"));
  }

  #[test]
  fn a_completed_clean_check_is_reused_after_the_page_is_edited() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick, reworded.</p>", &BOTH);
    let clean = "confirmed | [F1] Which store? | uncovered; none | no precedent\n\
                 confirmed | [F2] Which label? | uncovered; none | no precedent\n\
                 RESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &BOTH), report_at("c1", "completed", clean, BEFORE_THE_PAGE)]);

    assert_eq!(reuse(&home, &page, &BOTH).as_deref(), Some("c1"));
  }
}
