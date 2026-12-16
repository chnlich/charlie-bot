//! The page cold read's two rounds at the share gate. Each read of a page is recorded in the page's own session with the
//! codes its CODES line lists (`charliebot_tasks::page_read`). A single read that lists a code holds the share; a second
//! read decides it, whatever it lists, and a latest read that lists none lets the page go out.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::Context;
use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_store::Store;
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_advice::{finding_of, gloss_hint};
use charliebot_tasks::page_read::{self, FINDINGS_FIELD, PAGE_FIELD, READ_ID_FIELD};
use serde_json::Value;

use crate::check_history;

/// The reason the page at `page` may not go out yet, or `None` when it may. The reads of a page live in the session
/// whose directory holds the page, so a page outside every session has none.
pub fn hold(store: Option<&Store>, home: &Path, page: &Path) -> anyhow::Result<Option<String>> {
  let page =
    fs::canonicalize(page).with_context(|| format!("could not resolve {}", page.display()))?;
  let Some(session_id) = page_read::owning_session(home, &page)? else {
    return Ok(None);
  };
  let events = check_history::session_events_of(store, home, &session_id, &[COLD_READ_CHECK])?;
  Ok(held_codes(&events, &page)?.map(|codes| message(&codes)))
}

/// The text of a hold: the codes the single read listed, a request to read the page again, the plain-words advice for a
/// word the reader does not know, and the gloss line when a listed code is a shorthand.
fn message(codes: &[String]) -> String {
  let findings: Vec<String> = codes.iter().map(|code| finding_of(code)).collect();
  let hint = gloss_hint(&findings).map_or(String::new(), |hint| format!(" {hint}"));
  format!(
    "the page's cold read lists {} that the reader does not know or that stand without a readable name; run the page's \
     cold read again before it goes out. A word the reader does not know is replaced with plain words, or left out.{hint}",
    codes.join(", ")
  )
}

/// The codes of the one read of `page` in `events`, when that read lists some. Two or more reads, or a single read that
/// lists none, hold nothing.
fn held_codes(events: &[Value], page: &Path) -> anyhow::Result<Option<Vec<String>>> {
  let reads = distinct_reads(events, page);
  let [only] = reads.as_slice() else {
    return Ok(None);
  };
  let codes = only
    .get(FINDINGS_FIELD)
    .and_then(Value::as_array)
    .context("a page read record carries no findings list")?
    .iter()
    .filter_map(Value::as_str)
    .map(str::to_string)
    .collect::<Vec<String>>();
  Ok((!codes.is_empty()).then_some(codes))
}

/// The reads of `page` in `events`, one per read id. A replay of a cold-read run writes its record again with the same
/// read id, backend and answer, so those records count once. A record written before the read id was named has none,
/// and its backend and answer stand for its read.
fn distinct_reads<'a>(events: &'a [Value], page: &Path) -> Vec<&'a Value> {
  let mut seen = HashSet::new();
  events
    .iter()
    .filter(|event| is_read_of(event, page))
    .filter(|event| seen.insert(read_identity(event)))
    .collect()
}

/// The fields that name one read: its read id, its backend and its answer.
fn read_identity(event: &Value) -> [Option<&str>; 3] {
  [READ_ID_FIELD, "backend", "answer"].map(|field| event.get(field).and_then(Value::as_str))
}

/// Whether `event` records a read of `page`: a page-named check whose path resolves to `page`.
fn is_read_of(event: &Value, page: &Path) -> bool {
  event.get("name").and_then(Value::as_str) == Some(cold_read::PAGE)
    && event
      .get(PAGE_FIELD)
      .and_then(Value::as_str)
      .is_some_and(|recorded| fs::canonicalize(recorded).is_ok_and(|path| path == page))
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use serde_json::json;

  use super::*;
  use charliebot_tasks::cold_read_advice::GLOSS_HINT;

  fn page_file(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, "<p>a page</p>").expect("a page file");
    fs::canonicalize(path).expect("a resolved page path")
  }

  /// A read of `page` by the cold-read run `run`, with the `answer` it gave and the `codes` it lists.
  fn read_by(page: &Path, run: &str, answer: &str, codes: &[&str]) -> Value {
    json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::PAGE,
      PAGE_FIELD: page.display().to_string(),
      READ_ID_FIELD: run,
      "backend": "alpha",
      "answer": answer,
      FINDINGS_FIELD: codes,
    })
  }

  /// A read of `page` by the cold-read run `run`, whose answer is that run's own.
  fn read_of(page: &Path, run: &str, codes: &[&str]) -> Value {
    read_by(page, run, &format!("answer of {run}"), codes)
  }

  #[test]
  fn a_single_read_that_lists_a_code_holds_the_page() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let held = held_codes(&[read_of(&page, "run-1", &["F12"])], &page).expect("the held codes");
    assert_eq!(held, Some(vec!["F12".to_string()]));
  }

  #[test]
  fn a_second_read_decides_the_page_whatever_it_lists() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let again = [read_of(&page, "run-1", &["F12"]), read_of(&page, "run-2", &["F12"])];
    let cleared = [read_of(&page, "run-1", &["F12"]), read_of(&page, "run-2", &[])];
    assert_eq!(held_codes(&again, &page).expect("the held codes"), None);
    assert_eq!(held_codes(&cleared, &page).expect("the held codes"), None);
  }

  #[test]
  fn a_replayed_record_of_one_run_is_one_read() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let replayed = [read_of(&page, "run-1", &["F12"]), read_of(&page, "run-1", &["F12"])];
    assert_eq!(
      held_codes(&replayed, &page).expect("the held codes"),
      Some(vec!["F12".to_string()])
    );
  }

  #[test]
  fn a_second_run_with_the_same_answer_is_a_second_read() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let same = [
      read_by(&page, "run-1", "the same answer", &["F12"]),
      read_by(&page, "run-2", "the same answer", &["F12"]),
    ];
    assert_eq!(held_codes(&same, &page).expect("the held codes"), None);
  }

  #[test]
  fn legacy_duplicates_without_a_run_count_as_one_read() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let legacy = json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::PAGE,
      PAGE_FIELD: page.display().to_string(),
      "backend": "alpha",
      "answer": "the legacy answer",
      FINDINGS_FIELD: ["F12"],
    });
    let held = held_codes(&[legacy.clone(), legacy], &page).expect("the held codes");
    assert_eq!(held, Some(vec!["F12".to_string()]));
  }

  #[test]
  fn a_single_read_that_lists_none_holds_nothing() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    assert_eq!(held_codes(&[read_of(&page, "run-1", &[])], &page).expect("the held codes"), None);
  }

  #[test]
  fn reads_of_another_page_do_not_count() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let other = page_file(dir.path(), "plan_b.html");
    assert_eq!(
      held_codes(&[read_of(&other, "run-1", &["F12"])], &page).expect("the held codes"),
      None
    );
  }

  #[test]
  fn the_hold_names_the_codes_and_gives_the_gloss_line_only_for_a_shorthand() {
    let text = message(&["F12".to_string(), "D4".to_string()]);
    assert!(text.contains("F12, D4"), "{text}");
    assert!(text.ends_with(GLOSS_HINT), "{text}");
    let identifier = message(&["0a1c1ef".to_string()]);
    assert!(!identifier.contains("From now on"), "{identifier}");
  }
}
