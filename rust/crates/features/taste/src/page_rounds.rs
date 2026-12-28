//! The page cold read at the share gate: a page that no read has read is held, and so is one whose single read lists
//! codes. Each read of a page is recorded in the page's own session with the
//! codes its CODES line lists (`charliebot_tasks::page_read`). A single read that lists a code holds the share; a second
//! read decides it, whatever it lists, and a latest read that lists none lets the page go out.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::artifact_genre::Genre;
use charliebot_core::event_types::{self, COLD_READ_CHECK};
use charliebot_store::Store;
use charliebot_store::metadata::{TASK_TYPE_FIELD, TaskType};
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_advice::{finding_of, gloss_hint};
use charliebot_tasks::page_read::{
  self, DESCRIPTION_PREFIX, FINDINGS_FIELD, PAGE_FIELD, READ_ID_FIELD,
};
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

/// The cold-read hold alone, for a lane that runs no other check: the reason the session `session_id` may not deliver
/// the page at `page` for want of a cold read, or `None` when it may.
pub fn check_unread_page(
  store: Option<&Store>,
  home: &Path,
  session_id: Option<&str>,
  page: &Path,
) -> anyhow::Result<Option<String>> {
  let Some(GatedPage { path, owner, genre }) = gated_page(home, page)? else {
    return Ok(None);
  };
  let held = unread_hold(store, home, &owner, session_id, &path, genre)?;
  Ok(held.map(|reason| refusal(&path, &reason)))
}

/// An existing HTML file with a gated genre prefix inside a session's directory: its canonical path, the session that
/// holds it, and its genre.
pub(crate) struct GatedPage {
  pub(crate) path: PathBuf,
  pub(crate) owner: String,
  genre: Genre,
}

/// The gated page at `page`; `None` for any other file, which the gate does not judge.
pub(crate) fn gated_page(home: &Path, page: &Path) -> anyhow::Result<Option<GatedPage>> {
  if !page.is_file() || page.extension().and_then(OsStr::to_str) != Some("html") {
    return Ok(None);
  }
  let path =
    fs::canonicalize(page).with_context(|| format!("could not resolve {}", page.display()))?;
  let Some(owner) = page_read::owning_session(home, &path)? else {
    return Ok(None);
  };
  let genre = path
    .file_name()
    .and_then(OsStr::to_str)
    .and_then(|name| Genre::ALL.into_iter().find(|genre| name.starts_with(genre.file_prefix())));
  Ok(genre.map(|genre| GatedPage { path, owner, genre }))
}

/// The gate's refusal of the page at `page` for `reason`.
pub(crate) fn refusal(page: &Path, reason: &str) -> String {
  format!("{} may not be delivered yet: {reason}", page.display())
}

/// The number of cold-read children that ended with no answer after which a page passes `unread_hold`, so that failing
/// readers do not hold it for ever.
const FAILED_READS_THAT_RELEASE: usize = 2;

/// The reason the page at `page` (canonical, of genre `genre`, inside the directory of `owner`) may not leave the
/// session `caller` for want of a cold read, or `None` when it may: `owner` records a read of it, or
/// `FAILED_READS_THAT_RELEASE` cold-read children of it ended in `caller` with no answer.
fn unread_hold(
  store: Option<&Store>,
  home: &Path,
  owner: &str,
  caller: Option<&str>,
  page: &Path,
  genre: Genre,
) -> anyhow::Result<Option<String>> {
  // A waiting page's cold read runs at `web status set`.
  if genre == Genre::Waiting {
    return Ok(None);
  }
  let reads = check_history::session_events_of(store, home, owner, &[COLD_READ_CHECK])?;
  if !distinct_reads(&reads, page).is_empty() {
    return Ok(None);
  }
  if let Some(caller) = caller
    && unanswered_children(&check_history::session_events(store, home, caller)?, page)
      >= FAILED_READS_THAT_RELEASE
  {
    return Ok(None);
  }
  Ok(Some(format!(
    "no cold read of the page has answered; run `charliebot artifact check {} --genre {} --trigger \"<the message that \
     started the page>\"`. A manager's read runs as a child whose report wakes the session, so a read that already runs \
     needs only the wait",
    page.display(),
    genre.as_str()
  )))
}

/// The number of cold-read children of `page` that have ended. The caller has found no read of the page, so none of
/// them answered. A `waiting` report is from a child that has not ended.
fn unanswered_children(events: &[Value], page: &Path) -> usize {
  let children: HashSet<&str> = events
    .iter()
    .filter(|event| is_cold_read_delegation(event, page))
    .filter_map(|event| event.get(event_types::CHILD_SESSION_ID)?.as_str())
    .collect();
  let ended: HashSet<&str> = events
    .iter()
    .filter(|event| event.get("type").and_then(Value::as_str) == Some(event_types::CHILD_REPORT))
    .filter(|event| event.get("outcome").and_then(Value::as_str) != Some("waiting"))
    .filter_map(|event| event.get(event_types::CHILD_SESSION_ID)?.as_str())
    .collect();
  children.intersection(&ended).count()
}

/// Whether `event` delegates a cold read of `page`.
fn is_cold_read_delegation(event: &Value, page: &Path) -> bool {
  event.get("type").and_then(Value::as_str) == Some(event_types::TASK_DELEGATED)
    && event
      .get(event_types::DELEGATE_INVOCATION)
      .and_then(|invocation| invocation.get(TASK_TYPE_FIELD))
      .and_then(Value::as_str)
      == Some(TaskType::ColdRead.as_str())
    && event
      .get("description")
      .and_then(Value::as_str)
      .and_then(|text| text.lines().next()?.strip_prefix(DESCRIPTION_PREFIX))
      .is_some_and(|read| resolves_to(Path::new(read), page))
}

/// Whether the recorded path `recorded` names the canonical `page`.
fn resolves_to(recorded: &Path, page: &Path) -> bool {
  fs::canonicalize(recorded).is_ok_and(|path| path == page)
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
      .is_some_and(|recorded| resolves_to(Path::new(recorded), page))
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use serde_json::json;

  use super::*;
  use crate::test_support::{Home, SESSION};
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

  fn gate(home: &Home, page: &Path) -> Option<String> {
    check_unread_page(None, home.path(), Some(SESSION), page).expect("the gate runs")
  }

  #[test]
  fn an_own_page_with_no_cold_read_is_held_and_one_read_releases_that_page_only() {
    let home = Home::new();
    let page = home.unread_page(SESSION, "sitrep_a.html", "<p>Done.</p>", &[]);
    let other = home.unread_page(SESSION, "sitrep_b.html", "<p>Done.</p>", &[]);

    let reason = gate(&home, &page).expect("the unread page is held");

    let resolved = std::fs::canonicalize(&page).unwrap();
    assert!(reason.contains(&resolved.display().to_string()), "{reason}");
    assert!(reason.contains("--genre sitrep") && reason.contains("--trigger"), "{reason}");

    home.read(SESSION, &page);

    assert_eq!(gate(&home, &page), None);
    assert!(gate(&home, &other).is_some());
  }

  #[test]
  fn another_sessions_page_is_held_until_that_session_records_a_read() {
    let home = Home::new();
    let page = home.unread_page("s2", "sitrep_a.html", "<p>Done.</p>", &[]);
    assert!(gate(&home, &page).is_some());

    home.read("s2", &page);

    assert_eq!(gate(&home, &page), None);
  }

  #[test]
  fn a_waiting_page_and_a_file_the_gate_does_not_judge_need_no_cold_read() {
    let home = Home::new();
    let waiting = home.unread_page(SESSION, "waiting_a.html", "<p>Pick.</p>", &[]);
    let no_prefix = home.unread_page(SESSION, "notes.html", "<p>Done.</p>", &[]);
    let outside = home.path().join("sitrep_loose.html");
    std::fs::write(&outside, "<p>Done.</p>").unwrap();

    for page in [waiting, no_prefix, outside] {
      assert_eq!(gate(&home, &page), None, "{}", page.display());
    }
  }

  #[test]
  fn two_cold_read_children_that_ended_without_an_answer_release_a_page() {
    let home = Home::new();
    let page = home.unread_page("s2", "sitrep_a.html", "<p>Done.</p>", &[]);
    let delegated = |child: &str| {
      serde_json::json!({
        "type": event_types::TASK_DELEGATED,
        "description": format!("{}{}\n", page_read::DESCRIPTION_PREFIX, page.display()),
        "child_session_id": child,
        "delegate_invocation": { "task_type": "cold-read" },
      })
    };
    let failed = |child: &str| {
      serde_json::json!({
        "type": event_types::CHILD_REPORT,
        "child_session_id": child,
        "outcome": "failed",
      })
    };
    home.events(SESSION, &[delegated("c1"), failed("c1"), failed("c1"), delegated("c2")]);
    assert!(gate(&home, &page).is_some(), "one ended child still holds");

    home.events(SESSION, &[delegated("c1"), failed("c1"), delegated("c2"), failed("c2")]);

    assert_eq!(gate(&home, &page), None);
  }
}
