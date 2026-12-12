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
use charliebot_services::taste_hooks::PageForksSource;
use charliebot_store::Store;
use charliebot_tasks::review::read_run_conclusion;

use crate::anchor;
use crate::check_history::{self, ChildReport, TasteCheck};
use crate::citation_check;
use crate::fork_tag;
use crate::gloss_check;
use crate::page_rounds;
use crate::store::{self, RowStatus, Store as TasteRows};
use crate::verdict_report::{self, Category, Line};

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
  if let Some(reason) = gloss_check::check_page(page, home)? {
    return Ok(Some(refusal(page, &reason)));
  }
  if let Some(reason) = page_rounds::hold(store, home, page)? {
    return Ok(Some(refusal(page, &reason)));
  }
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
  if let Some(check) = checks.iter().rev().find(|check| check.report.is_none() && check.covers(&current)) {
    return Ok(Some(refusal(&page, &format!("the taste check is still running: session {}", check.child))));
  }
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
  let indexed = match usable_verdicts(home, check, report)? {
    Ok(indexed) => indexed,
    Err(reason) => return Ok(Some(refusal(&page, &reason))),
  };
  Ok(judge(&page, &indexed, &current, check, &cited.cited, &taste))
}

/// One verdict line of a completed check's report, with the index of the checked open decision it names.
pub(crate) struct IndexedVerdict {
  pub index: usize,
  pub line: Line,
}

/// The verdict lines of a completed check's report, each with the index of the checked open decision it names. The
/// inner error is the reason the report is unusable: it holds no verdict text, it fails `verdict_report::parse`, or
/// its lines do not name every checked open decision exactly once. An I/O failure reading the report is the outer
/// error.
pub(crate) fn usable_verdicts(
  home: &Path,
  check: &TasteCheck,
  report: &ChildReport,
) -> anyhow::Result<Result<Vec<IndexedVerdict>, String>> {
  let Some(text) = report_text(home, check, report)? else {
    return Ok(Err("the completed taste-match check holds no verdict report".to_owned()));
  };
  let verdicts = match verdict_report::parse(&text) {
    Ok(verdicts) => verdicts,
    Err(reason) => return Ok(Err(format!("the taste-match report is unusable: {reason}"))),
  };
  match index_verdicts(verdicts, &check.checked) {
    Ok(indexed) => Ok(Ok(indexed)),
    Err(reason) => Ok(Err(format!("the taste-match report is incomplete: {reason}"))),
  }
}

/// Maps each verdict line to its checked open decision, and requires each checked open decision to have one line.
fn index_verdicts(verdicts: Vec<Line>, checked: &[String]) -> Result<Vec<IndexedVerdict>, String> {
  let mut counts = vec![0_usize; checked.len()];
  let mut indexed = Vec::with_capacity(verdicts.len());
  for line in verdicts {
    let index = verdict_index(&line, checked)?;
    counts[index] += 1;
    indexed.push(IndexedVerdict { index, line });
  }
  for (question, count) in checked.iter().zip(counts) {
    if count != 1 {
      return Err(format!("open decision \"{question}\" has {count} verdict lines; expected one"));
    }
  }
  Ok(indexed)
}

/// The index of the checked open decision that `line` names. A claim with a fork tag names the decision at that
/// position, however the rest of the claim paraphrases the question. A claim without one names the decision whose
/// normalized question it contains, and it must contain exactly one.
fn verdict_index(line: &Line, checked: &[String]) -> Result<usize, String> {
  let tags = fork_tag::numbers_in(&line.claim);
  if tags.len() > 1 {
    return Err(format!("a verdict line names more than one fork tag: {}", line.text));
  }
  if let Some(number) = tags.first() {
    return number
      .parse::<usize>()
      .ok()
      .filter(|position| (1..=checked.len()).contains(position))
      .map(|position| position - 1)
      .ok_or_else(|| {
        format!("a verdict line names fork tag [F{number}], which no checked open decision has: {}", line.text)
      });
  }
  let claim = check_history::normalize(&line.claim);
  let matches: Vec<usize> = checked
    .iter()
    .enumerate()
    .filter(|(_, question)| claim.contains(question.as_str()))
    .map(|(index, _)| index)
    .collect();
  match matches.as_slice() {
    [index] => Ok(*index),
    _ => Err(format!("a verdict line names {} checked open decisions: {}", matches.len(), line.text)),
  }
}

/// The reason the verdicts hold the page back: an omission it still has, a settled decision still open, or an uncovered
/// decision whose step the rules let the session take still open.
fn judge(
  page: &Path,
  verdicts: &[IndexedVerdict],
  current: &[String],
  check: &TasteCheck,
  cited: &BTreeSet<String>,
  taste: &TasteRows,
) -> Option<String> {
  for IndexedVerdict { index, line } in verdicts {
    let question = &check.checked[*index];
    let still_open = current.iter().any(|open| open == question);
    if line.is_mismatch() && line.settles_by_precedent() && still_open {
      return Some(refusal(
        page,
        &format!(
          "settled-by-taste decision is still open: \"{question}\"; write it as one line of the page's settled block \
         (details#settled)"
        ),
      ));
    }
    if line.settles_on_recommendation() && still_open {
      return Some(refusal(
        page,
        &format!(
          "uncovered decision is still open: \"{question}\"; settle it on its recommendation and record it as an \
           Other Details entry with the reply that undoes it"
        ),
      ));
    }
    let requires_citations =
      line.omits_precedent() || (line.category == Category::HighConsequence && !line.is_mismatch());
    if requires_citations && still_open {
      let ids = anchor::required_ids(&line.anchor);
      if ids.is_empty() && line.omits_precedent() {
        return Some(refusal(page, &format!("an omission names no precedent: {}", line.text)));
      }
      // Only an active row can be cited, so an inactive, retired or unknown id never holds the page back.
      let uncited: Vec<String> = ids
        .iter()
        .filter(|id| matches!(taste.status(&format!("T{id}")), Some(RowStatus::Active)) && !cited.contains(*id))
        .map(|id| format!("T{id}"))
        .collect();
      if !uncited.is_empty() {
        return Some(refusal(
          page,
          &format!(
            "open decision \"{question}\" still omits precedent(s) {}; cite each id with its gloss (Naming in \
             `prompts/master.md`)",
            uncited.join(", ")
          ),
        ));
      }
    }
  }
  None
}

/// Whether the verdicts of a completed check still hold back the page at `page` as it stands now: the gate's own
/// judgement of them against the page's current citations and open decisions.
pub(crate) fn verdicts_hold_page(
  home: &Path,
  page: &Path,
  check: &TasteCheck,
  verdicts: &[IndexedVerdict],
  current: &[String],
) -> anyhow::Result<bool> {
  let html = fs::read_to_string(page).with_context(|| format!("could not read {}", page.display()))?;
  let taste = store::load_store(&store::taste_dir(home))?;
  let cited = citation_check::check_html(&html, &taste)?;
  Ok(judge(page, verdicts, current, check, &cited.cited, &taste).is_some())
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
  use crate::test_support::{
    Home, SESSION, active_row, delegation, delegation_listing, registry, report, running_release_started_now,
  };

  const CLEAN_OMISSION: &str =
    "mismatch | Which store? | omitted-taste; T1 | a plan precedent applies\nRESULT: 1 mismatch (0 approval)";
  const UNCOVERED: &str = "uncovered; none | no active precedent matches";
  const LONG_STORE: &str = "是否把导出任务迁移到区域性存储，并保留本地回退路径，包括跨区域复制的一致性与延迟预算？";
  const LABEL: &str = "Which label?";

  fn gate(home: &Home, page: &Path) -> Option<String> {
    check_page(&registry(), None, home.path(), SESSION, page).expect("the gate runs")
  }

  #[test]
  fn a_page_with_no_taste_check_is_refused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);

    let reason = gate(&home, &page).expect("the page is refused");

    assert!(reason.contains("no completed taste-match check") && reason.contains("has not run"), "{reason}");
  }

  #[test]
  fn a_clean_trailer_under_a_mismatch_is_refused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.rows(&[active_row("T1")]);
    let summary = "mismatch | Which store? | omitted-taste; T1 | a precedent applies\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", summary)]);

    let reason = gate(&home, &page).expect("the page is refused");

    assert!(reason.contains("contradicts 1 mismatch"), "{reason}");
  }

  #[test]
  fn a_report_must_judge_every_open_decision_and_cannot_leave_one_unverifiable() {
    let home = Home::new();
    let questions = ["Which store?", "Which label?"];
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &questions);
    let incomplete = format!("confirmed | Which store? | {UNCOVERED}\nRESULT: clean");
    home.events(SESSION, &[delegation("c1", &page, &questions), report("c1", "completed", &incomplete)]);

    let reason = gate(&home, &page).expect("the incomplete report is refused");

    assert!(reason.contains("report is incomplete") && reason.contains("Which label?"), "{reason}");

    let unverifiable = format!(
      "confirmed | Which store? | {UNCOVERED}\n\
       unverifiable | Which label? | none | the taste rows are unavailable\n\
       RESULT: clean"
    );
    home.events(SESSION, &[delegation("c2", &page, &questions), report("c2", "completed", &unverifiable)]);
    let reason = gate(&home, &page).expect("the unverifiable report is refused");

    assert!(reason.contains("unverifiable"), "{reason}");
  }

  #[test]
  fn a_report_claim_matches_after_whitespace_normalization() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let clean = format!("confirmed | Which  store? | {UNCOVERED}\nRESULT: clean");
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", &clean)]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn an_omitted_precedent_still_uncited_is_refused_and_a_revision_citing_it_passes() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.events(SESSION, &[delegation("c1", &v1, &["Which store?"]), report("c1", "completed", CLEAN_OMISSION)]);
    assert!(gate(&home, &v1).expect("v1 is refused").contains("omits precedent(s) T1"));

    let v2 =
      home.page(SESSION, "plan_export_v2.html", "<p>Pick, as T1（1-1：test row）decided.</p>", &["Which store?"]);

    assert_eq!(gate(&home, &v2), None);
  }

  #[test]
  fn a_settled_decision_still_open_is_refused_and_one_resolved_passes() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let both = ["Which store?", "Which label?"];
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let settled = format!(
      "mismatch | Which store? | settled-by-taste; T1 | an active row answers it\n\
       confirmed | Which label? | {UNCOVERED}\n\
       RESULT: 1 mismatch (0 approval)"
    );
    home.events(SESSION, &[delegation("c1", &v1, &both), report("c1", "completed", &settled)]);
    assert!(gate(&home, &v1).expect("v1 is refused").contains("settled-by-taste decision is still open"));

    let v2 = home.page(SESSION, "plan_export_v2.html", "<p>Pick.</p>", &["Which label?"]);

    assert_eq!(gate(&home, &v2), None);
  }

  #[test]
  fn an_uncovered_mismatch_still_open_is_refused_naming_it_and_one_settled_passes() {
    let home = Home::new();
    let both = ["Which store?", "Which label?"];
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let uncovered = format!(
      "mismatch | Which store? | {UNCOVERED}\n\
       confirmed | Which label? | {UNCOVERED}\n\
       RESULT: 1 mismatch (0 approval)"
    );
    home.events(SESSION, &[delegation("c1", &v1, &both), report("c1", "completed", &uncovered)]);

    let reason = gate(&home, &v1).expect("the open uncovered mismatch is refused");

    assert!(
      reason.contains(
        "uncovered decision is still open: \"Which store?\"; settle it on its recommendation and record it as an \
         Other Details entry with the reply that undoes it"
      ),
      "{reason}"
    );

    let v2 = home.page(SESSION, "plan_export_v2.html", "<p>Pick.</p>", &["Which label?"]);

    assert_eq!(gate(&home, &v2), None);
  }

  #[test]
  fn a_pure_merge_with_a_subset_of_open_decisions_passes_and_an_added_one_is_refused() {
    let home = Home::new();
    let both = ["Which store?", "Which label?"];
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let clean =
      format!("confirmed | Which store? | {UNCOVERED}\nconfirmed | Which label? | {UNCOVERED}\nRESULT: clean");
    home.events(SESSION, &[delegation("c1", &v1, &both), report("c1", "completed", &clean)]);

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
  fn paraphrased_and_truncated_titles_match_by_fork_tag() {
    let home = Home::new();
    let both = [LONG_STORE, LABEL];
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let clean = format!(
      "confirmed | [F1] 迁移导出任务...（截断） | {UNCOVERED}\nconfirmed | [F2] 标签? | {UNCOVERED}\nRESULT: clean"
    );
    home.events(SESSION, &[delegation("c1", &page, &both), report("c1", "completed", &clean)]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn a_settled_finding_on_a_paraphrased_title_is_refused_naming_its_question() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let both = [LONG_STORE, LABEL];
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let settled = format!(
      "confirmed | [F1] 迁移导出任务 | {UNCOVERED}\n\
       mismatch | [F2] 标签 | settled-by-taste; T1 | an active row answers it\n\
       RESULT: 1 mismatch (0 approval)"
    );
    home.events(SESSION, &[delegation("c1", &page, &both), report("c1", "completed", &settled)]);

    let reason = gate(&home, &page).expect("the settled decision is refused");

    assert!(
      reason.contains(&format!(
        "settled-by-taste decision is still open: \"{LABEL}\"; write it as one line of the page's settled block \
         (details#settled)"
      )),
      "{reason}"
    );
  }

  #[test]
  fn an_omission_on_a_paraphrased_title_is_refused_naming_its_question() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let both = [LONG_STORE, LABEL];
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let omitted = format!(
      "confirmed | [F1] 迁移导出任务 | {UNCOVERED}\n\
       mismatch | [F2] 标签 | omitted-taste; T1 | a precedent applies\n\
       RESULT: 1 mismatch (0 approval)"
    );
    home.events(SESSION, &[delegation("c1", &page, &both), report("c1", "completed", &omitted)]);

    let reason = gate(&home, &page).expect("the omission is refused");

    assert!(reason.contains(&format!("open decision \"{LABEL}\" still omits precedent(s) T1")), "{reason}");
  }

  #[test]
  fn malformed_fork_tags_fail_the_completeness_check() {
    let home = Home::new();
    let both = ["Which store?", LABEL];
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &both);
    let cases = [
      (
        format!("confirmed | [F1] Which store? | {UNCOVERED}\nconfirmed | [F1] Which store? | {UNCOVERED}"),
        "has 2 verdict lines",
      ),
      (format!("confirmed | [F1] Which store? | {UNCOVERED}"), "\"Which label?\" has 0 verdict lines"),
      (
        format!("confirmed | [F1] Which store? | {UNCOVERED}\nconfirmed | [F99] Which label? | {UNCOVERED}"),
        "fork tag [F99]",
      ),
      (
        format!("confirmed | [F0] Which store? | {UNCOVERED}\nconfirmed | [F2] Which label? | {UNCOVERED}"),
        "fork tag [F0]",
      ),
      (
        format!("confirmed | [F1] [F2] Which store? | {UNCOVERED}\nconfirmed | [F2] Which label? | {UNCOVERED}"),
        "more than one fork tag",
      ),
    ];
    for (lines, needle) in cases {
      let summary = format!("{lines}\nRESULT: clean");
      home.events(SESSION, &[delegation("c1", &page, &both), report("c1", "completed", &summary)]);

      let reason = gate(&home, &page).expect("the malformed report is refused");

      assert!(reason.contains("report is incomplete") && reason.contains(needle), "{needle}: {reason}");
    }
  }

  #[test]
  fn a_claim_paraphrased_without_a_tag_is_refused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let paraphrased = format!("confirmed | Which store, the export one? | {UNCOVERED}\nRESULT: clean");
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", &paraphrased)]);

    let reason = gate(&home, &page).expect("the paraphrased claim is refused");

    assert!(reason.contains("names 0 checked open decisions"), "{reason}");
  }

  #[test]
  fn a_ruled_out_precedent_in_the_evidence_is_not_demanded_of_an_omission() {
    let home = Home::new();
    home.rows(&[active_row("T901")]);
    let page =
      home.page(SESSION, "plan_export_v1.html", "<p>Pick, as T901（1-1：test row）decided.</p>", &["Which store?"]);
    let omitted =
      "mismatch | [F1] Which store? | omitted-taste; T901 | T1667 does not match\nRESULT: 1 mismatch (0 approval)";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", omitted)]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn a_ruled_out_precedent_in_the_evidence_is_not_demanded_of_a_confirmed_high_consequence() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let confirmed = "confirmed | [F1] Which store? | high-consequence; none | T1667 does not match\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", confirmed)]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn an_omission_whose_anchor_names_no_precedent_is_refused_even_when_the_evidence_names_one() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let omitted = "mismatch | [F1] Which store? | omitted-taste; none | T901 applies\nRESULT: 1 mismatch (0 approval)";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", omitted)]);

    let reason = gate(&home, &page).expect("the omission is refused");

    assert!(reason.contains("an omission names no precedent"), "{reason}");
  }

  #[test]
  fn a_reply_linking_a_page_with_open_decisions_is_refused() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let text = format!("Please read [the plan]({}).", page.display());

    let reason = check_text(&registry(), None, home.path(), SESSION, &text).expect("the gate runs");

    assert!(reason.expect("the reply is refused").contains("no completed taste-match check"));
  }

  #[test]
  fn a_none_anchor_whose_notes_name_considered_precedents_passes_uncited() {
    let home = Home::new();
    home.rows(&[active_row("T1777"), active_row("T1297")]);
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let confirmed = "confirmed | [F1] Which store? | high-consequence; none (T1777, T1297 considered) | the card is \
                     outside both precedents\nRESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", confirmed)]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn an_active_precedent_outside_the_notes_blocks_until_it_is_cited() {
    let home = Home::new();
    home.rows(&[active_row("T1830"), active_row("T1777")]);
    let v1 = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let confirmed = "confirmed | [F1] Which store? | high-consequence; T1830 (T1777 considered) | a boundary applies\n\
                     RESULT: clean";
    home.events(SESSION, &[delegation("c1", &v1, &["Which store?"]), report("c1", "completed", confirmed)]);

    let reason = gate(&home, &v1).expect("the uncited precedent is refused");

    assert!(reason.contains("still omits precedent(s) T1830") && !reason.contains("T1777"), "{reason}");

    let v2 =
      home.page(SESSION, "plan_export_v2.html", "<p>Pick, as T1830（1-1：test row）decided.</p>", &["Which store?"]);

    assert_eq!(gate(&home, &v2), None);
  }

  #[test]
  fn an_inactive_or_unknown_precedent_in_the_anchor_never_holds_the_page_back() {
    let home = Home::new();
    let superseded = crate::store::Row { supersedes: Some("T5".to_owned()), ..active_row("T6") };
    home.rows(&[active_row("T5"), superseded]);
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let confirmed = "confirmed | [F1] Which store? | high-consequence; T5 (T6 considered), T999 | a boundary applies\n\
                     RESULT: clean";
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", confirmed)]);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn a_check_still_running_is_named_with_its_session_not_reported_as_never_run() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"])]);

    let reason = gate(&home, &page).expect("the page is refused while the check runs");

    assert!(reason.contains("the taste check is still running: session c1"), "{reason}");
    assert!(!reason.contains("has not run"), "{reason}");
  }

  #[test]
  fn a_matching_running_check_takes_precedence_over_an_older_completed_check() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let clean = "confirmed | [F1] Which store? | uncovered; none | no active precedent matches\nRESULT: clean";
    home.events(
      SESSION,
      &[
        delegation("c1", &page, &["Which store?"]),
        report("c1", "completed", clean),
        delegation("c2", &page, &["Which store?"]),
      ],
    );

    let reason = gate(&home, &page).expect("the page waits for the newer matching check");

    assert!(reason.contains("the taste check is still running: session c2"), "{reason}");
  }

  #[test]
  fn a_withheld_duplicate_after_a_completed_check_still_judges_the_completed_report() {
    let home = Home::new();
    home.rows(&[active_row("T1")]);
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    home.events(
      SESSION,
      &[
        delegation("c1", &page, &["Which store?"]),
        report("c1", "completed", CLEAN_OMISSION),
        report("c1", "blocked", "launch withheld: task c1 is completed"),
      ],
    );

    let reason = gate(&home, &page).expect("the omission is refused, not the missing check");

    assert!(reason.contains("omits precedent(s) T1"), "{reason}");
  }

  /// Session 5b2e37ae, 12-08: check 9553ed74 completed with fork E as `mismatch`, its same spec was delegated again
  /// and withheld, then check 96421612 completed with fork E as `confirmed`. The hand-written spec lists fork E as
  /// `[E]`, the page's own ordinal. The verdict lines are the recorded ones: an anchor needs no `;`.
  #[test]
  fn the_recorded_check_listing_a_page_ordinal_passes_after_a_withheld_repeat() {
    let home = Home::new();
    home.rows(&[active_row("T1746")]);
    let question = "要不要把 9 次断开发给 Google 问？";
    let page = home.page(
      SESSION,
      "debug_gemini_neon_408_v1.html",
      "<p>Pick, as T1746（1-1：test row）decided.</p>",
      &[question],
    );
    let fork_e = format!("[E] {question}");
    let mismatch =
      format!("mismatch | {fork_e} | omitted-taste; T1746 | a precedent applies\nRESULT: 1 mismatch (0 approval)");
    let anchor = "high-consequence T1470 T1746 T1903 T1921 T1914 T1507 T1509 T1560 T710";
    let confirmed = format!("confirmed | {fork_e} | {anchor} | the send stays with the user\nRESULT: clean");
    home.events(
      SESSION,
      &[
        delegation_listing("9553", &page, &[fork_e.as_str()]),
        report("9553", "completed", &mismatch),
        delegation_listing("9553", &page, &[fork_e.as_str()]),
        report("9553", "blocked", "launch withheld: task 9553 is completed"),
        delegation_listing("96421612", &page, &[fork_e.as_str()]),
        report("96421612", "completed", &confirmed),
      ],
    );

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn a_withheld_repeat_logged_after_a_newer_completed_check_does_not_shadow_it() {
    let home = Home::new();
    home.rows(&[active_row("T1746")]);
    let page =
      home.page(SESSION, "plan_export_v1.html", "<p>Pick, as T1746（1-1：test row）decided.</p>", &["Which store?"]);
    let settled =
      "mismatch | [F1] Which store? | settled-by-taste; T1746 | a row answers it\nRESULT: 1 mismatch (0 approval)";
    let confirmed = "confirmed | [F1] Which store? | high-consequence; T1746 | a boundary applies\nRESULT: clean";
    home.events(
      SESSION,
      &[
        delegation("c1", &page, &["Which store?"]),
        report("c1", "completed", settled),
        delegation("c2", &page, &["Which store?"]),
        report("c2", "completed", confirmed),
        delegation("c1", &page, &["Which store?"]),
        report("c1", "blocked", "launch withheld: task c1 is completed"),
      ],
    );

    assert_eq!(gate(&home, &page), None);
  }

  /// The taste row `id` decided 10-19 in UTC: the date the fixture pages' glosses carry.
  fn decided_10_19(id: &str) -> crate::store::Row {
    crate::store::Row { decided_at: "2026-10-19T22:43:38Z".to_owned(), ..active_row(id) }
  }

  /// Writes a fixture page as it is, with no open decision.
  fn fixture_page(home: &Home, name: &str, body: &str) -> PathBuf {
    let dir = home.session_dir(SESSION);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::write(path.with_extension("forks"), "").unwrap();
    path
  }

  #[test]
  fn a_page_with_a_bare_taste_id_is_refused_by_the_page_check_and_by_a_reply_link() {
    let home = Home::new();
    let _release = running_release_started_now();
    home.rows(&[decided_10_19("T978")]);
    let page = fixture_page(&home, "plan_bare_v1.html", include_str!("../tests/fixtures/pages/bare_taste_id.html"));

    let reason = gate(&home, &page).expect("the bare id page is refused");
    assert!(reason.contains("shorthand-glossed: T978 has no gloss"), "{reason}");

    let text = format!("Please read [the plan]({}).", page.display());
    let linked = check_text(&registry(), None, home.path(), SESSION, &text).expect("the gate runs");
    assert!(linked.expect("the reply is refused").contains("shorthand-glossed: T978"));
  }

  #[test]
  fn a_bare_id_only_in_a_demo_block_and_a_glossed_page_pass_the_page_check() {
    let home = Home::new();
    home.rows(&[decided_10_19("T978")]);
    let demo = fixture_page(&home, "plan_demo_v1.html", include_str!("../tests/fixtures/pages/demo_before_after.html"));
    let glossed =
      fixture_page(&home, "plan_glossed_v1.html", include_str!("../tests/fixtures/pages/glossed_page.html"));

    assert_eq!(gate(&home, &demo), None);
    assert_eq!(gate(&home, &glossed), None);
  }
}
