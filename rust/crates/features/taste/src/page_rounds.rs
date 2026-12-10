//! The page cold read's two rounds at the share gate. Each read of a page is recorded in the page's own session with the
//! codes its CODES line lists (`charliebot_tasks::page_read`). A single read that lists a code holds the share; a second
//! read decides it, whatever it lists, and a latest read that lists none lets the page go out.

use std::fs;
use std::path::Path;

use anyhow::Context;
use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_store::Store;
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_shorthand::HINT;
use charliebot_tasks::page_read::{self, FINDINGS_FIELD, PAGE_FIELD};
use serde_json::Value;

use crate::check_history;

/// The reason the page at `page` may not go out yet, or `None` when it may. The reads of a page live in the session
/// whose directory holds the page, so a page outside every session has none.
pub fn hold(store: Option<&Store>, home: &Path, page: &Path) -> anyhow::Result<Option<String>> {
  let page = fs::canonicalize(page).with_context(|| format!("could not resolve {}", page.display()))?;
  let Some(session_id) = page_read::owning_session(home, &page)? else {
    return Ok(None);
  };
  let events = check_history::session_events_of(store, home, &session_id, &[COLD_READ_CHECK])?;
  Ok(held_codes(&events, &page)?.map(|codes| message(&codes)))
}

/// The text of a hold: the codes the single read listed, a request to read the page again, and the gloss hint.
fn message(codes: &[String]) -> String {
  format!(
    "the page's cold read lists {} without a gloss or a readable name; run the page's cold read again before it goes out. {HINT}",
    codes.join(", ")
  )
}

/// The codes of the one read of `page` in `events`, when that read lists some. Two or more reads, or a single read that
/// lists none, hold nothing.
fn held_codes(events: &[Value], page: &Path) -> anyhow::Result<Option<Vec<String>>> {
  let reads: Vec<&Value> = events.iter().filter(|event| is_read_of(event, page)).collect();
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

  fn page_file(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, "<p>a page</p>").expect("a page file");
    fs::canonicalize(path).expect("a resolved page path")
  }

  fn read_of(page: &Path, codes: &[&str]) -> Value {
    json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::PAGE,
      PAGE_FIELD: page.display().to_string(),
      FINDINGS_FIELD: codes,
    })
  }

  #[test]
  fn a_single_read_that_lists_a_code_holds_the_page() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let held = held_codes(&[read_of(&page, &["F12"])], &page).expect("the held codes");
    assert_eq!(held, Some(vec!["F12".to_string()]));
  }

  #[test]
  fn a_second_read_decides_the_page_whatever_it_lists() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let again = [read_of(&page, &["F12"]), read_of(&page, &["F12"])];
    let cleared = [read_of(&page, &["F12"]), read_of(&page, &["none"])];
    assert_eq!(held_codes(&again, &page).expect("the held codes"), None);
    assert_eq!(held_codes(&cleared, &page).expect("the held codes"), None);
  }

  #[test]
  fn a_single_read_that_lists_none_holds_nothing() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    assert_eq!(held_codes(&[read_of(&page, &[])], &page).expect("the held codes"), None);
  }

  #[test]
  fn reads_of_another_page_do_not_count() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let page = page_file(dir.path(), "plan_a.html");
    let other = page_file(dir.path(), "plan_b.html");
    assert_eq!(held_codes(&[read_of(&other, &["F12"])], &page).expect("the held codes"), None);
  }

  #[test]
  fn the_hold_names_the_codes_and_ends_with_the_gloss_hint() {
    let text = message(&["F12".to_string(), "D4".to_string()]);
    assert!(text.contains("F12, D4"), "{text}");
    assert!(text.ends_with(HINT), "{text}");
  }
}
