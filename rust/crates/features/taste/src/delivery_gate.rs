//! The pre-delivery gate of a manager's page. A page of this session that still holds an open decision goes out only
//! when a completed taste-match check of its lineage judged it and the page now answers that check. The gate reads one
//! session's history and that session's files, and no other session's.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_compat::file_urls;
use charliebot_core::config::sessions_dir_in;
use charliebot_registry::taste_hooks::PageForksSource;
use charliebot_store::Store;
use charliebot_tasks::review::read_run_conclusion;

use crate::check_history::{self, ChildReport, TasteCheck};
use crate::citation_check;
use crate::store::{self, RowStatus, Store as TasteRows};
use crate::verdict_report::{self, Line};

/// The file-name prefixes of the page genres this gate judges.
const GENRE_PREFIXES: [&str; 6] = ["plan_", "understanding_", "debug_", "waiting_", "sitrep_", "explain_"];

/// The reason a reply text's links name a page that may not go out yet, or `None` when every local page it links may.
/// Each local file the text links runs the page gate.
pub fn check_text(
  source: &dyn PageForksSource,
  store: Option<&Store>,
  home: &Path,
  session_id: &str,
  text: &str,
) -> anyhow::Result<Option<String>> {
  for link in file_urls::scan_link_targets(text) {
    let Some(page) = file_urls::host_file(Some(link.target.as_str())).map_err(anyhow::Error::msg)? else {
      continue;
    };
    if let Some(reason) = check_page(source, store, home, session_id, &page)? {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// The reason the page at `page` may not go out yet, or `None` when it may. A page outside this session, or one
/// that holds no open decision, may go out.
pub fn check_page(
  source: &dyn PageForksSource,
  store: Option<&Store>,
  home: &Path,
  session_id: &str,
  page: &Path,
) -> anyhow::Result<Option<String>> {
  let Some(page) = in_scope(home, session_id, page)? else {
    return Ok(None);
  };
  let current = source.page_forks_reader()?.open_fork_questions(&page)?;
  if current.is_empty() {
    return Ok(None);
  }
  let html = fs::read_to_string(&page).with_context(|| format!("could not read {}", page.display()))?;
  let taste = store::load_store(&store::taste_dir(home))?;
  let cited = citation_check::check_html(&html, &taste)?;
  let (cited_ok, cited_detail) = cited.outcome();
  if !cited_ok {
    return Ok(Some(refusal(&page, &format!("taste-cited: {cited_detail}"))));
  }
  let events = check_history::session_events(store, home, session_id)?;
  let checks = check_history::lineage_checks(&events, &page);
  let completed = checks.iter().rev().find_map(|check| check.completed_report().map(|report| (check, report)));
  let Some((check, report)) = completed else {
    return Ok(Some(refusal(&page, "no completed taste-match check of this page; the taste check has not run")));
  };
  let unchecked: Vec<&String> = current.iter().filter(|question| !check.checked.contains(*question)).collect();
  if !unchecked.is_empty() {
    let names = unchecked.iter().map(|question| format!("\"{question}\"")).collect::<Vec<_>>().join(", ");
    return Ok(Some(refusal(
      &page,
      &format!("open decision(s) not in the completed taste-match check: {names}; run the taste check again"),
    )));
  }
  let Some(text) = report_text(home, check, report)? else {
    return Ok(Some(refusal(&page, "the completed taste-match check holds no verdict report")));
  };
  let verdicts = match verdict_report::parse(&text) {
    Ok(verdicts) => verdicts,
    Err(reason) => return Ok(Some(refusal(&page, &format!("the taste-match report is unusable: {reason}")))),
  };
  if let Err(reason) = report_coverage(&verdicts, &check.checked) {
    return Ok(Some(refusal(&page, &format!("the taste-match report is incomplete: {reason}"))));
  }
  Ok(judge(&page, &verdicts, &current, check, &cited.cited, &taste))
}

/// Whether every open decision in the delegated spec has exactly one report line naming it.
fn report_coverage(verdicts: &[Line], checked: &[String]) -> Result<(), String> {
  let mut counts = vec![0_usize; checked.len()];
  for line in verdicts {
    let claim = check_history::normalize(&line.claim);
    let matches: Vec<usize> = checked
      .iter()
      .enumerate()
      .filter(|(_, question)| claim.contains(question.as_str()))
      .map(|(index, _)| index)
      .collect();
    if matches.len() != 1 {
      return Err(format!("a verdict line names {} checked open decisions: {}", matches.len(), line.text));
    }
    counts[matches[0]] += 1;
  }
  for (question, count) in checked.iter().zip(counts) {
    if count != 1 {
      return Err(format!("open decision \"{question}\" has {count} verdict lines; expected one"));
    }
  }
  Ok(())
}

/// The reason the verdicts hold the page back: an omission it still has, or a settled decision still open.
fn judge(
  page: &Path,
  verdicts: &[Line],
  current: &[String],
  check: &TasteCheck,
  cited: &BTreeSet<String>,
  taste: &TasteRows,
) -> Option<String> {
  for line in verdicts {
    let claim = check_history::normalize(&line.claim);
    let question = check.checked.iter().find(|question| claim.contains(question.as_str())).unwrap();
    let still_open = current.iter().any(|open| open == question);
    if line.is_mismatch() && line.settles_by_precedent() && still_open {
      return Some(refusal(page, &format!("settled-by-taste decision is still open: \"{question}\"")));
    }
    let requires_citations =
      line.omits_precedent() || line.category == verdict_report::Category::HighConsequence && !line.is_mismatch();
    if requires_citations && still_open {
      let ids = citation_check::named_ids(&line.text);
      if ids.is_empty() && line.omits_precedent() {
        return Some(refusal(page, &format!("an omission names no precedent: {}", line.text)));
      }
      let uncited: Vec<String> = ids
        .iter()
        .filter(|id| !(cited.contains(*id) && matches!(taste.status(&format!("T{id}")), Some(RowStatus::Active))))
        .map(|id| format!("T{id}"))
        .collect();
      if !uncited.is_empty() {
        return Some(refusal(
          page,
          &format!("open decision \"{question}\" still omits precedent(s) {}", uncited.join(", ")),
        ));
      }
    }
  }
  None
}

/// The verdict text of a completed check: its summary when the summary holds a whole report, else the conclusion of
/// the child's run. A summary the report parser rejects is judged as it stands.
fn report_text(home: &Path, check: &TasteCheck, report: &ChildReport) -> anyhow::Result<Option<String>> {
  if verdict_report::is_complete(&report.summary) {
    return Ok(Some(report.summary.clone()));
  }
  let Some(run) = &check.run else {
    return Ok(None);
  };
  read_run_conclusion(&check_history::child_run_dir(home, &check.child, run))
}

/// The page's canonical path when it is an existing HTML file of this session with a gated genre prefix; `None` for any
/// other file, which the gate does not judge.
fn in_scope(home: &Path, session_id: &str, page: &Path) -> anyhow::Result<Option<PathBuf>> {
  if !page.is_file() || page.extension().and_then(OsStr::to_str) != Some("html") {
    return Ok(None);
  }
  let session_dir = sessions_dir_in(home).join(session_id);
  if !session_dir.is_dir() {
    return Ok(None);
  }
  let canonical = fs::canonicalize(page).with_context(|| format!("could not resolve {}", page.display()))?;
  let session_dir = fs::canonicalize(&session_dir)?;
  if !canonical.starts_with(&session_dir) {
    return Ok(None);
  }
  let gated = canonical
    .file_name()
    .and_then(OsStr::to_str)
    .is_some_and(|name| GENRE_PREFIXES.iter().any(|prefix| name.starts_with(prefix)));
  Ok(gated.then_some(canonical))
}

fn refusal(page: &Path, reason: &str) -> String {
  format!("{} may not be delivered yet: {reason}", page.display())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::{Home, SESSION, active_row, delegation, registry, report};

  const CLEAN_OMISSION: &str = "mismatch | Which store? | plan | omitted-taste T1\nRESULT: 1 mismatch (0 approval)";

  fn gate(home: &Home, page: &Path) -> Option<String> {
    check_page(&registry(), None, home.path(), SESSION, page).expect("the gate runs")
  }

  #[test]
  fn a_page_with_no_completed_check_is_refused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"])]);

    let reason = gate(&home, &page).expect("the page is refused");

    assert!(reason.contains("no completed taste-match check"), "{reason}");
  }

  #[test]
  fn a_clean_trailer_under_a_mismatch_is_refused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.rows(&[active_row("T1")]);
    let summary = "mismatch | Which store? | plan | omitted-taste T1\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", summary)]);

    let reason = gate(&home, &page).expect("the page is refused");

    assert!(reason.contains("contradicts 1 mismatch"), "{reason}");
  }

  #[test]
  fn a_report_must_judge_every_open_decision_and_cannot_leave_one_unverifiable() {
    let home = Home::new();
    let questions = ["Which store?", "Which label?"];
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &questions);
    let incomplete = "confirmed | Which store? | plan | uncovered\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &questions), report("c1", "completed", incomplete)]);

    let reason = gate(&home, &page).expect("the incomplete report is refused");

    assert!(reason.contains("report is incomplete") && reason.contains("Which label?"), "{reason}");

    let unverifiable = "confirmed | Which store? | plan | uncovered\n\
                       unverifiable | Which label? | plan | the taste rows are unavailable\n\
                       RESULT: clean";
    home.events(SESSION, &[delegation("c2", &page, &questions), report("c2", "completed", unverifiable)]);
    let reason = gate(&home, &page).expect("the unverifiable report is refused");

    assert!(reason.contains("unverifiable"), "{reason}");
  }

  #[test]
  fn a_report_claim_matches_after_whitespace_normalization() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let clean = "confirmed | Which  store? | plan | uncovered\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", clean)]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn an_omitted_precedent_still_uncited_is_refused_and_a_revision_citing_it_passes() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.events(SESSION, &[delegation("c1", &v1, &["Which store?"]), report("c1", "completed", CLEAN_OMISSION)]);
    assert!(gate(&home, &v1).expect("v1 is refused").contains("omits precedent(s) T1"));

    let v2 = home.page(SESSION, "plan_export_v2.html", "<p>Pick, as T1 decided.</p>", &["Which store?"]);

    assert_eq!(gate(&home, &v2), None);
  }

  #[test]
  fn a_settled_decision_still_open_is_refused_and_one_resolved_passes() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let both = ["Which store?", "Which label?"];
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let settled = "mismatch | Which store? | plan | settled-by-taste T1\n\
                     confirmed | Which label? | plan | uncovered\n\
                     RESULT: 1 mismatch (0 approval)";
    home.events(SESSION, &[delegation("c1", &v1, &both), report("c1", "completed", settled)]);
    assert!(gate(&home, &v1).expect("v1 is refused").contains("settled-by-taste decision is still open"));

    let v2 = home.page(SESSION, "plan_export_v2.html", "<p>Pick.</p>", &["Which label?"]);

    assert_eq!(gate(&home, &v2), None);
  }

  #[test]
  fn a_pure_merge_with_a_subset_of_open_decisions_passes_and_an_added_one_is_refused() {
    let home = Home::new();
    let both = ["Which store?", "Which label?"];
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let clean =
      "confirmed | Which store? | plan | uncovered\nconfirmed | Which label? | plan | uncovered\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &v1, &both), report("c1", "completed", clean)]);

    let merged = home.page(SESSION, "plan_export_v2.html", "<p>Pick.</p>", &["Which store?"]);
    assert_eq!(gate(&home, &merged), None);

    let added = home.page(SESSION, "plan_export_v3.html", "<p>Pick.</p>", &["Which store?", "Which cache?"]);
    let reason = gate(&home, &added).expect("the added open decision is refused");
    assert!(reason.contains("\"Which cache?\""), "{reason}");
  }

  #[test]
  fn a_page_of_another_session_passes() {
    let home = Home::new();
    let page = home.page("s2", "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn a_page_with_an_unknown_precedent_is_refused_before_the_verdict() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>See T99.</p>", &["Which store?"]);
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", "RESULT: clean")]);

    let reason = gate(&home, &page).expect("the page is refused");

    assert!(reason.contains("taste-cited") && reason.contains("T99"), "{reason}");
  }

  #[test]
  fn a_page_without_open_decisions_passes() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Settled.</p>", &[]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn a_reply_linking_a_page_with_open_decisions_is_refused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let text = format!("Please read [the plan]({}).", page.display());

    let reason = check_text(&registry(), None, home.path(), SESSION, &text).expect("the gate runs");

    assert!(reason.expect("the reply is refused").contains("no completed taste-match check"));
  }
}
