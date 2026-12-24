//! The verdict that each open decision and settled line of a page's lineage holds: the newest usable verdict of that item
//! across the lineage's completed taste-match checks. A check's report is usable only when it judges every item the check
//! listed, so an unusable report gives no verdict.

use std::collections::BTreeMap;
use std::path::Path;

use charliebot_store::run_conclusion::read_run_conclusion;

use crate::check_history::{self, ChildReport, TasteCheck};
use crate::fork_tag::{self, Kind};
use crate::verdict_report::{self, Line};

/// The verdict of one open decision or settled line: the item's normalized text as its check listed it, and the time its
/// report was recorded.
pub(crate) struct ItemVerdict {
  pub kind: Kind,
  pub item: String,
  pub line: Line,
  pub timestamp: Option<String>,
}

/// The newest usable verdict of each item in a lineage, and the reason that the newest unusable completed report gives.
pub(crate) struct NewestVerdicts {
  pub verdicts: Vec<ItemVerdict>,
  pub unusable: Option<String>,
}

impl NewestVerdicts {
  /// The usable verdict of the item `item` of `kind`, if the lineage holds one.
  pub(crate) fn find(&self, kind: Kind, item: &str) -> Option<&ItemVerdict> {
    self.verdicts.iter().find(|verdict| verdict.kind == kind && verdict.item == item)
  }
}

/// Merges the completed checks of a lineage, given oldest first, so that a newer usable verdict replaces an older one of
/// the same item. An unusable report gives no verdict to the items it listed, so an older verdict of those items does
/// not stand; the reason of the newest unusable report is kept for the refusal text.
pub(crate) fn newest_verdicts(
  home: &Path,
  checks: &[TasteCheck],
) -> anyhow::Result<NewestVerdicts> {
  let mut by_item: BTreeMap<(Kind, String), ItemVerdict> = BTreeMap::new();
  let mut unusable = None;
  for check in checks {
    let Some(report) = check.completed_report() else {
      continue;
    };
    match usable_verdicts(home, check, report)? {
      Ok(verdicts) => {
        for verdict in verdicts {
          by_item.insert((verdict.kind, verdict.item.clone()), verdict);
        }
      }
      Err(reason) => {
        for question in &check.checked {
          by_item.remove(&(Kind::Open, question.clone()));
        }
        for line in &check.settled {
          by_item.remove(&(Kind::Settled, line.clone()));
        }
        unusable = Some(reason);
      }
    }
  }
  Ok(NewestVerdicts { verdicts: by_item.into_values().collect(), unusable })
}

/// The verdicts of a completed check's report, each with the item it names. The inner error is the reason the report is
/// unusable: it holds no verdict text, it fails `verdict_report::parse`, or its lines do not name every checked open
/// decision and settled line exactly once. An I/O failure reading the report is the outer error.
fn usable_verdicts(
  home: &Path,
  check: &TasteCheck,
  report: &ChildReport,
) -> anyhow::Result<Result<Vec<ItemVerdict>, String>> {
  let Some(text) = report_text(home, check, report)? else {
    return Ok(Err("the completed taste-match check holds no verdict report".to_owned()));
  };
  let verdicts = match verdict_report::parse(&text) {
    Ok(verdicts) => verdicts,
    Err(reason) => return Ok(Err(format!("the taste-match report is unusable: {reason}"))),
  };
  match index_verdicts(verdicts, check, report.timestamp.as_deref()) {
    Ok(indexed) => Ok(Ok(indexed)),
    Err(reason) => Ok(Err(format!("the taste-match report is incomplete: {reason}"))),
  }
}

/// Names each verdict line's item, and requires each checked open decision and settled line to have exactly one line.
/// A line whose claim names no checked item, by its fork tag or its question, is not judged.
fn index_verdicts(
  verdicts: Vec<Line>,
  check: &TasteCheck,
  timestamp: Option<&str>,
) -> Result<Vec<ItemVerdict>, String> {
  let mut open_counts = vec![0_usize; check.checked.len()];
  let mut settled_counts = vec![0_usize; check.settled.len()];
  let mut named = Vec::with_capacity(verdicts.len());
  for line in verdicts {
    let Some((kind, index)) = verdict_index(&line, &check.checked, &check.settled)? else {
      continue;
    };
    match kind {
      Kind::Open => open_counts[index] += 1,
      Kind::Settled => settled_counts[index] += 1,
    }
    let item = match kind {
      Kind::Open => check.checked[index].clone(),
      Kind::Settled => check.settled[index].clone(),
    };
    named.push(ItemVerdict { kind, item, line, timestamp: timestamp.map(str::to_owned) });
  }
  for (question, count) in check.checked.iter().zip(open_counts) {
    if count != 1 {
      return Err(format!("open decision \"{question}\" has {count} verdict lines; expected one"));
    }
  }
  for (text, count) in check.settled.iter().zip(settled_counts) {
    if count != 1 {
      return Err(format!("settled line \"{text}\" has {count} verdict lines; expected one"));
    }
  }
  Ok(named)
}

/// The checked item that `line` names, by its kind and position, or `None` when the line names no checked item: its fork
/// tag names a position that the spec did not list, or its claim contains no checked question. A claim with a fork tag
/// names the item at that position, however the rest of the claim paraphrases it. A claim without one names the open
/// decision whose normalized question it contains, and it must not contain two.
fn verdict_index(
  line: &Line,
  checked: &[String],
  settled: &[String],
) -> Result<Option<(Kind, usize)>, String> {
  let tags = fork_tag::tags_in(&line.claim);
  if tags.len() > 1 {
    return Err(format!("a verdict line names more than one fork tag: {}", line.text));
  }
  if let Some((kind, number)) = tags.iter().next() {
    let items = match kind {
      Kind::Open => checked,
      Kind::Settled => settled,
    };
    return Ok(
      number
        .parse::<usize>()
        .ok()
        .filter(|position| (1..=items.len()).contains(position))
        .map(|position| (*kind, position - 1)),
    );
  }
  let claim = check_history::normalize(&line.claim);
  let matches: Vec<usize> = checked
    .iter()
    .enumerate()
    .filter(|(_, question)| claim.contains(question.as_str()))
    .map(|(index, _)| index)
    .collect();
  match matches.as_slice() {
    [index] => Ok(Some((Kind::Open, *index))),
    [] => Ok(None),
    _ => {
      Err(format!("a verdict line names {} checked open decisions: {}", matches.len(), line.text))
    }
  }
}

/// The verdict text of a completed check: its summary when the summary holds a whole report, else the conclusion of
/// the child's run: the run the report names, else the delegation's. A summary the report parser rejects is judged as it
/// stands.
fn report_text(
  home: &Path,
  check: &TasteCheck,
  report: &ChildReport,
) -> anyhow::Result<Option<String>> {
  if verdict_report::is_complete(&report.summary) {
    return Ok(Some(report.summary.clone()));
  }
  let Some(run) = report.run.as_ref().or(check.run.as_ref()) else {
    return Ok(None);
  };
  read_run_conclusion(&check_history::child_run_dir(home, &check.child, run))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::event_types;

  use super::*;
  use crate::delivery_gate::check_page;
  use crate::test_support::{Home, SESSION, delegation, registry, report};

  /// A rerun after a failed first run reports under a new run id, which the report's `result_refs` names. A report that
  /// names no run reads the delegation's run.
  #[test]
  fn the_verdict_is_read_from_the_run_the_report_names_else_the_delegations_run() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let gate =
      || check_page(&registry(), None, home.path(), SESSION, &page).expect("the gate runs");
    let conclude = |run: &str| {
      let dir = check_history::child_run_dir(home.path(), "c1", run);
      fs::create_dir_all(&dir).unwrap();
      let clean = "confirmed | [F1] Which store? | uncovered; none | no active precedent matches\nRESULT: clean";
      fs::write(dir.join("report.md"), clean).unwrap();
    };
    let mut rerun = report("c1", "completed", "The check finished.");
    rerun[event_types::RESULT_REFS] = serde_json::json!(["spec:abc", "run:run-rerun"]);
    conclude("run-rerun");
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), rerun]);
    assert_eq!(gate(), None);

    let unnamed = report("c1", "completed", "The check finished.");
    home.events(SESSION, &[delegation("c1", &page, &["Which store?"]), unnamed]);
    let reason = gate().expect("the delegation's run holds no conclusion yet");
    assert!(reason.contains("holds no verdict report"), "{reason}");
    conclude("run-c1");
    assert_eq!(gate(), None);
  }

  /// A report summary that quotes only the trailer and the opening of a longer conclusion is not the verdict report.
  #[test]
  fn an_excerpt_with_the_trailer_first_is_judged_from_the_conclusion() {
    let home = Home::new();
    let page = home.page(SESSION, "plan_export_v1.html", "<p>Pick.</p>", &["Which store?"]);
    let dir = check_history::child_run_dir(home.path(), "c1", "run-c1");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
      dir.join("report.md"),
      "I checked one decision:\n\nconfirmed | [F1] Which store? | uncovered; none | no precedent\nRESULT: clean",
    )
    .unwrap();
    let excerpt = "RESULT: clean\n\nI checked one decision:\n\ncharliebot session conclusion --session c1 --run run-c1";
    home.events(
      SESSION,
      &[delegation("c1", &page, &["Which store?"]), report("c1", "completed", excerpt)],
    );
    assert_eq!(
      check_page(&registry(), None, home.path(), SESSION, &page).expect("the gate runs"),
      None
    );
  }
}
