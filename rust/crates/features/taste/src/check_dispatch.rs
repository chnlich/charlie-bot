//! The taste-match dispatch: starts a read-only `verify` child that judges a page's open decisions and settled lines
//! against the taste table and the earlier answers. The child lists only the items that need a new verdict, and a running
//! check of this session that already lists all of them is reused instead. The child's task is the shared spec template
//! with the page, its items and the earlier answers filled in.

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

use crate::check_history::{self, TasteCheck};
use crate::delivery_gate;
use crate::fork_tag::{self, Kind};
use crate::item_verdicts;
use crate::line_answers::{self, EarlierAnswer};

/// The spec template, read from the repository.
const SPEC_PATH: &str = "skills/file-server/taste_check_spec.md";

/// The template's placeholders: the page's canonical path, the bulleted items (open decisions, then settled lines), and
/// the bulleted earlier answers.
const PAGE_PLACEHOLDER: &str = "{page}";
const ITEMS_PLACEHOLDER: &str = "{items_list}";
const EARLIER_ANSWERS_PLACEHOLDER: &str = "{earlier_answers}";

/// Starts the taste-match check of `page` for the manager session `session_id`, listing the open decisions and settled
/// lines that need a new verdict (see `listed_items`). Reuses a running check of this session that lists all of them.
/// Returns the line that says which.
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
  let checks = check_history::lineage_checks(&events, page);
  let (open, settled) = listed_items(home, page, &checks, &open, &settled)?;
  if open.is_empty() && settled.is_empty() {
    return Ok(
      "taste check not needed: each open decision and settled line already has a verdict on this page as it stands\n"
        .to_owned(),
    );
  }
  if let Some(check) = running_check(&checks, &open, &settled) {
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
  let result = client::post(task_routes::DELEGATE_PATH, payload, Some(Box::new(readback)), &[])
    .map_err(cli_error)?;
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

/// The open decisions and settled lines of the page that a new taste-match check must list: each one with no usable
/// verdict in the page's lineage, and each one whose newest usable verdict the page has changed since and still holds
/// back. An item whose verdict the page has not changed since is not listed, because a new check would judge the same
/// page the same way.
pub(crate) fn listed_items(
  home: &Path,
  page: &Path,
  checks: &[TasteCheck],
  open: &[String],
  settled: &[String],
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
  let newest = item_verdicts::newest_verdicts(home, checks)?;
  let mut listed_open = Vec::new();
  let mut listed_settled = Vec::new();
  let items = open
    .iter()
    .map(|question| (Kind::Open, question))
    .chain(settled.iter().map(|line| (Kind::Settled, line)));
  for (kind, item) in items {
    let needs_check = match newest.find(kind, item) {
      None => true,
      Some(verdict) => {
        edited_after(page, verdict.timestamp.as_deref())?
          && delivery_gate::holds_page(home, page, verdict, open, settled)?
      }
    };
    if needs_check {
      match kind {
        Kind::Open => listed_open.push(item.clone()),
        Kind::Settled => listed_settled.push(item.clone()),
      }
    }
  }
  Ok((listed_open, listed_settled))
}

/// The newest running check of the lineage that lists every one of the items, which a new check would only repeat.
fn running_check<'a>(
  checks: &'a [TasteCheck],
  open: &[String],
  settled: &[String],
) -> Option<&'a TasteCheck> {
  checks.iter().rev().find(|check| check.report.is_none() && check.covers(open, settled))
}

/// Whether the page's modification time is later than the report timestamp `stamp` of a completed check.
fn edited_after(page: &Path, stamp: Option<&str>) -> anyhow::Result<bool> {
  let stamp = stamp.context("the completed taste-match report carries no timestamp")?;
  let recorded = OffsetDateTime::parse(stamp, &Rfc3339).with_context(|| {
    format!("the completed taste-match report's timestamp is not RFC 3339: {stamp}")
  })?;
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
  let template =
    std::fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))?;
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
        format!(
          "- A{} {} -> {} ({})",
          index + 1,
          answer.question,
          answer.answer,
          paths::display(&answer.page)
        )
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
    assert!(
      !spec.contains("{page}")
        && !spec.contains("{items_list}")
        && !spec.contains("{earlier_answers}")
    );
    let none = render_spec(repo.path(), page, &open, &settled, &[]).unwrap();
    assert!(none.contains("### Earlier Answers\nnone\n## Expected"));
  }
}

#[cfg(test)]
mod listing_tests {
  use super::*;
  use crate::check_history::session_events;
  use crate::test_support::{Home, SESSION, active_row, delegation, report, report_at};

  const BOTH: [&str; 2] = ["Which store?", "Which label?"];
  const UNCOVERED: &str = "uncovered; none | no active precedent matches";

  /// A report recorded before any page the tests write, so a page written after the report counts as edited after it.
  const BEFORE_THE_PAGE: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

  /// The open decisions and settled lines a new check of `page` lists, when the page holds `open` and `settled`, read
  /// from the home's chat events.
  fn listed(
    home: &Home,
    page: &Path,
    open: &[&str],
    settled: &[&str],
  ) -> (Vec<String>, Vec<String>) {
    let events = session_events(None, home.path(), SESSION).expect("the history reads");
    let checks = check_history::lineage_checks(&events, page);
    let open: Vec<String> = open.iter().map(|question| (*question).to_owned()).collect();
    let settled: Vec<String> = settled.iter().map(|line| (*line).to_owned()).collect();
    listed_items(home.path(), page, &checks, &open, &settled).expect("the listing reads")
  }

  #[test]
  fn an_item_with_no_verdict_is_listed_and_an_unedited_verdict_is_not() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    home.settle(&page, &["Which cache? yes"]);

    let settled = ["Which cache? yes"];
    let both_listed =
      (vec!["Which store?".to_owned(), "Which label?".to_owned()], vec![settled[0].to_owned()]);
    assert_eq!(listed(&home, &page, &BOTH, &settled), both_listed);

    let clean = format!(
      "confirmed | [F1] Which store? | {UNCOVERED}\n\
       confirmed | [F2] Which label? | {UNCOVERED}\n\
       RESULT: clean"
    );
    home.events(SESSION, &[delegation("c1", &page, &BOTH), report("c1", "completed", &clean)]);

    assert_eq!(listed(&home, &page, &BOTH, &[]), (vec![], vec![]));
  }

  #[test]
  fn a_verdict_the_edited_page_still_holds_back_is_listed_again_and_one_it_now_meets_is_not() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    let omitted = format!(
      "mismatch | [F1] Which store? | omitted-taste; T1 | a precedent applies\n\
       confirmed | [F2] Which label? | {UNCOVERED}\nRESULT: 1 mismatch (0 approval)"
    );
    home.events(
      SESSION,
      &[delegation("c1", &v1, &BOTH), report_at("c1", "completed", &omitted, BEFORE_THE_PAGE)],
    );

    let v2 = home.page(SESSION, "plan_export_v2.html", "<p>Pick, still open.</p>", &BOTH);
    assert_eq!(listed(&home, &v2, &BOTH, &[]), (vec!["Which store?".to_owned()], vec![]));

    let v3 = home.page(
      SESSION,
      "plan_export_v3.html",
      "<p>Pick, as T1（1-1：test row）decided.</p>",
      &BOTH,
    );
    assert_eq!(listed(&home, &v3, &BOTH, &[]), (vec![], vec![]));
  }

  #[test]
  fn a_running_check_is_reused_only_when_it_lists_every_listed_item() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &BOTH);
    let failed = vec![delegation("c1", &page, &BOTH), report("c1", "failed", "")];
    home.events(SESSION, &failed);
    let events = session_events(None, home.path(), SESSION).expect("the history reads");
    let checks = check_history::lineage_checks(&events, &page);
    assert!(running_check(&checks, &["Which store?".to_owned()], &[]).is_none());

    home.events(SESSION, &[delegation("c2", &page, &["Which store?"])]);
    let events = session_events(None, home.path(), SESSION).expect("the history reads");
    let checks = check_history::lineage_checks(&events, &page);
    assert_eq!(
      running_check(&checks, &["Which store?".to_owned()], &[]).map(|check| check.child.as_str()),
      Some("c2")
    );
    assert!(
      running_check(&checks, &["Which store?".to_owned(), "Which label?".to_owned()], &[])
        .is_none()
    );
  }
}
