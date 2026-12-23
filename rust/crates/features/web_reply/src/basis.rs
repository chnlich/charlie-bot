//! The deterministic text-basis checks of the web reply package, opt-in through `web_reply.basis_checks`.
//!
//! A basis reference names the text a judgment rests on: a memory entry line (`memory/entries/<topic>/<file>.md:<line>`)
//! or a session event (`event <session>/<event>`, see `basis_events`). The checks add no stored field, no command option
//! and no model call: they read the files a reference names. With the section unset, no check runs.
//!
//! The write gate (`refuse_missing_basis`) checks only the Waiting on you items the stored status does not already hold
//! by id, so an untouched item passes when a set changes only Now or Remaining. The read mark (`mark_recheck`) compares
//! each cited rule file's mtime with the item's own `since`, never the shown time a confirm refreshes, and it changes no
//! stored state.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use axum::http::StatusCode;
use charliebot_core::config::{CharlieBotConfig, sessions_dir_in};
use charliebot_core::home::memory_entries_dir;
use charliebot_core::regex_classes::compile_automata_regex;
use charliebot_store::metadata::UtcDateTime;
use regex::Regex;
use serde_json::Value;
use time::OffsetDateTime;

use crate::basis_events::check_event_ref;
use crate::config::basis_checks;
use crate::login_wait;
use crate::metadata::WaitingItem;
use crate::reply::WebReplyError;
use crate::status_record::{WAITING_FIELD, WebStatus};
use crate::waiting_id;

/// A memory entry citation: `memory/entries/<topic>/<file>.md:<line>`, with an optional `$CHARLIEBOT_HOME/` or
/// `~/.charliebot/` prefix. The boundary class keeps the citation from matching inside a longer path.
static MEMORY_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
  compile_automata_regex(
    r"(?:^|[^A-Za-z0-9_./~$-])((?:\$CHARLIEBOT_HOME/|~/\.charliebot/)?memory/entries/([A-Za-z0-9._-]+)/([A-Za-z0-9._-]+)\.md:([0-9]+))",
  )
});

/// An event citation: `event <session>/<event>`. The boundary class keeps `pre-event` style words from matching.
static EVENT_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
  compile_automata_regex(r"(?:^|[^A-Za-z0-9_-])(event[ \t]+([0-9A-Za-z-]+)/([0-9A-Za-z-]+))")
});

/// One parsed basis reference and the span of text it covers, so the explanation check can remove it.
pub(crate) struct BasisRef {
  start: usize,
  end: usize,
  kind: RefKind,
}

enum RefKind {
  Memory { topic: String, file: String, line: String },
  Event { session: String, event: String },
}

/// Every basis reference `text` carries, in text order. A line reference followed by another digit, letter, `_`, `:` or
/// `-` is not a citation but a longer token, so it does not parse; a `.` ends the citation unless a digit follows it.
pub(crate) fn basis_refs(text: &str) -> Vec<BasisRef> {
  let mut refs = Vec::new();
  for captures in MEMORY_REF_RE.captures_iter(text) {
    let whole = captures.get(1).expect("the pattern has a first group");
    if !line_ref_closed(text, whole.end()) {
      continue;
    }
    refs.push(BasisRef {
      start: whole.start(),
      end: whole.end(),
      kind: RefKind::Memory {
        topic: captures[2].to_string(),
        file: format!("{}.md", &captures[3]),
        line: captures[4].to_string(),
      },
    });
  }
  for captures in EVENT_REF_RE.captures_iter(text) {
    let whole = captures.get(1).expect("the pattern has a first group");
    if text[whole.end()..].chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
      continue;
    }
    refs.push(BasisRef {
      start: whole.start(),
      end: whole.end(),
      kind: RefKind::Event { session: captures[2].to_string(), event: captures[3].to_string() },
    });
  }
  refs.sort_by_key(|reference| reference.start);
  refs
}

/// Whether the text at `end` does not continue the `:<line>` citation: a digit, letter, `_`, `:` or `-` continues it,
/// and a `.` continues it only when a digit follows.
fn line_ref_closed(text: &str, end: usize) -> bool {
  let mut chars = text[end..].chars();
  match chars.next() {
    None => true,
    Some('.') => !chars.next().is_some_and(|c| c.is_ascii_digit()),
    Some(c) => !(c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-')),
  }
}

/// Whether the text that remains when the citations and the `strip` phrases are removed holds no letter or digit: the
/// blocked step or judgment a citation must accompany is missing. An ASCII phrase is removed case-insensitively.
fn explanation_is_empty(text: &str, refs: &[BasisRef], strip: &[&str]) -> bool {
  let mut rest = String::with_capacity(text.len());
  let mut pos = 0;
  for reference in refs {
    rest.push_str(&text[pos..reference.start]);
    pos = reference.end;
  }
  rest.push_str(&text[pos..]);
  for phrase in strip {
    rest = if phrase.is_ascii() {
      rest.to_ascii_lowercase().replace(&phrase.to_ascii_lowercase(), "")
    } else {
      rest.replace(phrase, "")
    };
  }
  !rest.chars().any(char::is_alphanumeric)
}

/// Check one memory citation: the topic stays inside `memory/entries`, the file exists inside it, and `line` is a 1-based
/// line number the file has. A line number that does not fit a `usize` is reported with its own text.
fn check_memory_ref(entries_dir: &Path, topic: &str, file: &str, line: &str) -> Result<(), String> {
  let shown = format!("memory/entries/{topic}/{file}:{line}");
  if topic.is_empty() || matches!(topic, "." | "..") {
    return Err(format!("{shown}: the topic leaves memory/entries"));
  }
  let line =
    line.parse::<usize>().map_err(|_| format!("{shown}: the line number {line} is too large"))?;
  let canonical_entries = entries_dir
    .canonicalize()
    .map_err(|error| format!("{shown}: memory/entries is unavailable ({:?})", error.kind()))?;
  let canonical = match entries_dir.join(topic).join(file).canonicalize() {
    Ok(canonical) => canonical,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Err(format!("{shown}: no such file"));
    }
    Err(error) => return Err(format!("{shown}: cannot resolve the file ({:?})", error.kind())),
  };
  if !canonical.starts_with(&canonical_entries) {
    return Err(format!("{shown}: the path leaves memory/entries"));
  }
  let content = fs::read_to_string(&canonical)
    .map_err(|error| format!("{shown}: cannot read the file ({:?})", error.kind()))?;
  let lines = content.lines().count();
  if line == 0 {
    return Err(format!("{shown}: line numbers start at 1"));
  }
  if line > lines {
    return Err(format!("{shown}: the file has {lines} lines"));
  }
  Ok(())
}

/// Whether `text` carries a citation that resolves and an explanation beyond the citations and `strip`. A text whose
/// citations all fail names each failure.
pub(crate) fn check_basis(
  entries_dir: &Path,
  sessions_dir: &Path,
  text: &str,
  strip: &[&str],
) -> Result<(), String> {
  let refs = basis_refs(text);
  if refs.is_empty() {
    return Err(
      "names no basis reference: give memory/entries/<topic>/<file>.md:<line> or event <session>/<event>".to_string(),
    );
  }
  if explanation_is_empty(text, &refs, strip) {
    return Err("holds only the reference, not the step or judgment it rests on".to_string());
  }
  let mut failures = Vec::new();
  let mut resolved = false;
  for reference in &refs {
    let result = match &reference.kind {
      RefKind::Memory { topic, file, line } => check_memory_ref(entries_dir, topic, file, line),
      RefKind::Event { session, event } => check_event_ref(sessions_dir, session, event),
    };
    match result {
      Ok(()) => resolved = true,
      Err(reason) => failures.push(reason),
    }
  }
  if resolved {
    Ok(())
  } else {
    Err(format!("no basis reference resolves ({})", failures.join("; ")))
  }
}

/// The write gate of a Waiting on you set. Each item the stored status does not already hold by id needs a `context`
/// whose basis reference resolves. A `/host-auth` login panel row is exempt: its own channel check already gates the
/// write. The refusal is HTTP 422 and stores nothing; with the switch off the gate passes every set.
pub(crate) async fn refuse_missing_basis(
  config: &CharlieBotConfig,
  stored: Option<&WebStatus>,
  items: &[WaitingItem],
) -> Result<(), WebReplyError> {
  if !basis_checks(config).require_waiting_basis {
    return Ok(());
  }
  let stored_items = stored.map_or(&[][..], |status| status.waiting.as_slice());
  let checked: Vec<WaitingItem> = items_needing_basis(stored_items, items)
    .into_iter()
    .filter(|item| !login_wait::is_panel_row(item.link.as_deref()))
    .collect();
  if checked.is_empty() {
    return Ok(());
  }
  let entries_dir = memory_entries_dir(&config.charliebot_home);
  let sessions_dir = sessions_dir_in(&config.charliebot_home);
  let failures = tokio::task::spawn_blocking(move || {
    checked
      .iter()
      .filter_map(|item| {
        check_basis(&entries_dir, &sessions_dir, item.context.as_deref().unwrap_or_default(), &[])
          .err()
          .map(|reason| format!("waiting item {:?}: {reason}", item.text))
      })
      .collect::<Vec<_>>()
  })
  .await
  .map_err(|error| WebReplyError::Failed(anyhow::anyhow!("the basis check stopped: {error}")))?;
  if failures.is_empty() {
    return Ok(());
  }
  let details =
    failures.iter().map(|failure| format!("- {failure}")).collect::<Vec<_>>().join("\n");
  Err(WebReplyError::refused(
    StatusCode::UNPROCESSABLE_ENTITY,
    format!(
      "Waiting on you items need a basis reference in context; nothing was stored:\n{details}"
    ),
  ))
}

/// The new waiting items and the items whose context changed, paired with stored items by text first and then link.
/// This is the same continuation rule `assign_since` uses: a reworded item on the same link keeps its basis context.
fn items_needing_basis(stored: &[WaitingItem], items: &[WaitingItem]) -> Vec<WaitingItem> {
  let mut available: Vec<Option<&WaitingItem>> = stored.iter().map(Some).collect();
  let mut previous: Vec<Option<&WaitingItem>> = vec![None; items.len()];
  for (index, item) in items.iter().enumerate() {
    if let Some(position) =
      available.iter().position(|old| old.is_some_and(|old| old.text == item.text))
    {
      previous[index] = available[position].take();
    }
  }
  for (index, item) in items.iter().enumerate() {
    if previous[index].is_some() {
      continue;
    }
    let link = item.link.as_deref().unwrap_or_default();
    if let Some(position) = available
      .iter()
      .position(|old| old.is_some_and(|old| old.link.as_deref().unwrap_or_default() == link))
    {
      previous[index] = available[position].take();
    }
  }
  items
    .iter()
    .enumerate()
    .filter(|(index, item)| previous[*index].is_none_or(|old| old.context != item.context))
    .map(|(_, item)| item.clone())
    .collect()
}

/// The memory rule files a context cites whose mtime is newer than `since`. Only memory citations count: an event
/// citation names a fact, not a rule that can go stale. A missing, unreadable or out-of-directory file marks nothing.
fn stale_rule_files(entries_dir: &Path, context: &str, since: UtcDateTime) -> Vec<String> {
  let Ok(canonical_entries) = entries_dir.canonicalize() else { return Vec::new() };
  let mut seen = HashSet::new();
  let mut stale = Vec::new();
  for reference in basis_refs(context) {
    let RefKind::Memory { topic, file, .. } = &reference.kind else { continue };
    if topic.is_empty()
      || matches!(topic.as_str(), "." | "..")
      || !seen.insert((topic.clone(), file.clone()))
    {
      continue;
    }
    let path: PathBuf = entries_dir.join(topic).join(file);
    let Ok(canonical) = path.canonicalize() else { continue };
    if !canonical.starts_with(&canonical_entries) {
      continue;
    }
    let Ok(modified) = fs::metadata(&canonical).and_then(|meta| meta.modified()) else { continue };
    if UtcDateTime::from(OffsetDateTime::from(modified)) > since {
      stale.push(format!("memory/entries/{topic}/{file}"));
    }
  }
  stale
}

/// Adds `stale_rule_files` to one read-only waiting item when a cited rule file is newer than its `since`. This also
/// serves derived items, which carry their own `since` but have no stored item id.
pub(crate) fn mark_recheck_item(
  config: &CharlieBotConfig,
  payload: &mut Value,
  context: Option<&str>,
  since: UtcDateTime,
) {
  if !basis_checks(config).require_waiting_basis {
    return;
  }
  let Some(context) = context else { return };
  let entries_dir = memory_entries_dir(&config.charliebot_home);
  let stale = stale_rule_files(&entries_dir, context, since);
  if !stale.is_empty() {
    payload["stale_rule_files"] = Value::from(stale);
  }
}

/// Adds `stale_rule_files` to each row of a status read's waiting list that names a stored item with a rule file newer
/// than the item's `since`. The row's `item_id` names the item. With the switch off, or when no rule file is stale, the
/// list is unchanged. The stored state is never written.
pub(crate) fn mark_recheck(config: &CharlieBotConfig, payload: &mut Value, items: &[WaitingItem]) {
  if !basis_checks(config).require_waiting_basis {
    return;
  }
  let Some(rows) = payload.get_mut(WAITING_FIELD).and_then(Value::as_array_mut) else { return };
  for item in items {
    let (Some(context), Some(since)) = (item.context.as_deref(), item.since) else { continue };
    let item_id = waiting_id::item_id(item);
    for row in rows
      .iter_mut()
      .filter(|row| row.get("item_id").and_then(Value::as_str) == Some(item_id.as_str()))
    {
      mark_recheck_item(config, row, Some(context), since);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use tempfile::TempDir;
  use time::Duration;

  fn shown_refs(text: &str) -> Vec<String> {
    basis_refs(text)
      .into_iter()
      .map(|reference| text[reference.start..reference.end].to_string())
      .collect()
  }

  fn entries_with(file: &str, body: &str) -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("a temp dir");
    let entries = temp.path().join("entries");
    fs::create_dir_all(entries.join("policy")).expect("a topic directory");
    fs::write(entries.join("policy").join(file), body).expect("the entry file");
    (temp, entries)
  }

  #[test]
  fn memory_references_parse_with_their_prefix_and_line() {
    for text in [
      "Basis: memory/entries/policy/rules.md:12",
      "Basis: $CHARLIEBOT_HOME/memory/entries/policy/rules.md:12",
      "Basis: ~/.charliebot/memory/entries/policy/rules.md:12.",
      "(memory/entries/a.b_c-d/e_f-g.md:3)",
    ] {
      assert_eq!(shown_refs(text).len(), 1, "{text}");
    }
  }

  #[test]
  fn a_longer_token_after_the_line_number_is_no_reference() {
    for text in [
      "memory/entries/a/b.md:12x",
      "memory/entries/a/b.md:12:3",
      "memory/entries/a/b.md:12-4",
      "memory/entries/a/b.md:12.5",
    ] {
      assert!(shown_refs(text).is_empty(), "{text}");
    }
  }

  #[test]
  fn the_explanation_check_ignores_references_and_stripped_phrases() {
    let only = "memory/entries/a/b.md:1 event s/e";
    let refs = basis_refs(only);
    assert_eq!(refs.len(), 2);
    assert!(explanation_is_empty(only, &refs, &[]));

    let judged = "waits on the rule memory/entries/a/b.md:1";
    assert!(!explanation_is_empty(judged, &basis_refs(judged), &[]));

    let claimed = "Nothing needed memory/entries/a/b.md:1";
    assert!(explanation_is_empty(claimed, &basis_refs(claimed), &["nothing NEEDED"]));
  }

  #[test]
  fn a_memory_line_must_be_a_real_one_based_line() {
    let (_temp, entries) = entries_with("rules.md", "first\nsecond\n");
    assert!(check_memory_ref(&entries, "policy", "rules.md", "2").is_ok());
    assert!(check_memory_ref(&entries, "policy", "rules.md", "0").is_err());
    let beyond =
      check_memory_ref(&entries, "policy", "rules.md", "3").expect_err("line 3 is past the end");
    assert!(beyond.contains("the file has 2 lines"), "{beyond}");
  }

  #[test]
  fn an_oversized_line_number_is_reported_not_read_as_zero() {
    let (_temp, entries) = entries_with("rules.md", "first\n");
    let oversized = "99999999999999999999999999999999";
    let error =
      check_memory_ref(&entries, "policy", "rules.md", oversized).expect_err("the line overflows");
    assert!(error.contains(oversized), "{error}");
    assert!(!error.contains(":0"), "{error}");
  }

  #[test]
  fn a_topic_that_leaves_the_entries_directory_is_refused() {
    let (_temp, entries) = entries_with("rules.md", "first\n");
    assert!(check_memory_ref(&entries, "..", "rules.md", "1").is_err());
    assert!(check_memory_ref(&entries, ".", "rules.md", "1").is_err());
  }

  #[test]
  fn a_stale_rule_file_is_marked_only_when_newer_than_since() {
    let (_temp, entries) = entries_with("rules.md", "first\n");
    let context = "waits on memory/entries/policy/rules.md:1";
    let file = entries.join("policy").join("rules.md");
    let modified =
      OffsetDateTime::from(fs::metadata(&file).and_then(|meta| meta.modified()).expect("an mtime"));
    let before = UtcDateTime::from(modified - Duration::hours(1));
    let after = UtcDateTime::from(modified + Duration::hours(1));
    assert_eq!(
      stale_rule_files(&entries, context, before),
      vec!["memory/entries/policy/rules.md".to_string()]
    );
    assert!(stale_rule_files(&entries, context, after).is_empty());
  }
}
