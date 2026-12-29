//! The taste gate of a web reply: a reply that links a page of its session with an unchecked choice precedent is
//! refused before anything is recorded. The judgment lives in `features/taste`; this module asks the registry's taste
//! hooks for the reason, and `reply.rs` maps that reason to the reply's HTTP status.
//!
//! The taste gate of a status set runs on its Waiting on you pages. `waiting_refusal` selects the pages to check and
//! returns the refusal, and `cli.rs` stops the command with it.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::response::field;
use charliebot_compat::file_urls;
use charliebot_core::event_types;
use charliebot_core::release_start::release_started_at;
use charliebot_services::page_gate;
use charliebot_services::{FeatureContext, RuntimeHooks};
use serde_json::Value;

use crate::status_record::WAITING_FIELD;

/// The reason `text` may not be recorded because a page it links fails the taste gate of `session_id`, or `None` when
/// every page it links may go out.
pub fn unchecked_taste_reason(
  features: &FeatureContext,
  home: &Path,
  session_id: &str,
  text: &str,
) -> anyhow::Result<Option<String>> {
  features.hooks.taste_hooks()?.check_delivery_text(
    &*features.hooks,
    Some(features.store.as_ref()),
    home,
    session_id,
    text,
  )
}

/// The reason `text` may not be recorded because a page it links renders broken, or `None` when every page it links
/// passes the page gate.
pub(crate) async fn broken_page_reason(
  features: &FeatureContext,
  text: &str,
) -> anyhow::Result<Option<String>> {
  let mut pages = Vec::new();
  for link in file_urls::scan_link_targets(text) {
    pages.extend(file_urls::host_file(Some(link.target.as_str())).map_err(anyhow::Error::msg)?);
  }
  if pages.is_empty() {
    return Ok(None);
  }
  let gate = features.hooks.page_gate_runner()?;
  let chrome_bin = features.config.get()?.headless_chrome_bin.clone();
  tokio::task::spawn_blocking(move || page_gate::refusal(gate, &chrome_bin, true, &pages)).await?
}

/// The start of the running release, which the page cutover of a status set judges the submitted pages against: a page
/// last modified before it was written by a server without the gate. The start is read by `charliebot_core`, from the
/// release link the switch makes, so no instant is set by hand.
pub(crate) fn release_start() -> Result<SystemTime, CliExit> {
  release_started_at().map_err(|error| CliExit::error(error.to_string()))
}

/// The stored status that a status set reads: one `status_read` when the set changes Now (`needs_now`) or when a
/// submitted page predates the release, the only pages that a stored link can exempt. Otherwise the set reads nothing
/// and gets `null`. `released` runs only when the set submits a page, so a set that links none reads no release start.
pub(crate) fn stored_status_for_set(
  needs_now: bool,
  submitted: &[PathBuf],
  released: impl FnOnce() -> Result<SystemTime, CliExit>,
  read: impl FnOnce() -> Result<Value, CliExit>,
) -> Result<Value, CliExit> {
  let predates_release = if submitted.is_empty() {
    false
  } else {
    let released = released()?;
    submitted.iter().any(|page| predates(page, released, modified_on_disk))
  };
  if needs_now || predates_release { read() } else { Ok(Value::Null) }
}

/// The refusal for the submitted Waiting on you pages of a status set, or `None` when no selected page is refused.
/// `current` is the stored status from `stored_status_for_set`, or `null` when that read nothing. Then no submitted page
/// predates the release, so every submitted page is checked.
pub(crate) fn waiting_refusal(
  registry: &RuntimeHooks,
  home: &Path,
  session_id: &str,
  submitted: &[PathBuf],
  current: &Value,
  released: SystemTime,
) -> Result<Option<String>, CliExit> {
  let stored = if current.is_null() {
    Vec::new()
  } else {
    waiting_pages(field(current, event_types::WEB_STATUS)?.get(WAITING_FIELD))?
  };
  let gated = gated_waiting_pages(submitted, &stored, released, modified_on_disk);
  check_taste_pages(registry, home, session_id, &gated)
    .map_err(|error| CliExit::error(format!("{error:#}")))
}

/// The host files that the items of a `waiting` list link, in list order. A missing or null list names no page.
pub(crate) fn waiting_pages(waiting: Option<&Value>) -> Result<Vec<PathBuf>, CliExit> {
  let mut pages = Vec::new();
  for item in waiting.and_then(Value::as_array).into_iter().flatten() {
    if let Some(page) =
      file_urls::host_file(item.get("link").and_then(Value::as_str)).map_err(CliExit::error)?
    {
      pages.push(page);
    }
  }
  Ok(pages)
}

/// The first page that the taste hooks refuse, with the hooks' reason, or `None` when every page may go out.
pub(crate) fn check_taste_pages(
  registry: &RuntimeHooks,
  home: &Path,
  session_id: &str,
  pages: &[PathBuf],
) -> anyhow::Result<Option<String>> {
  let taste = registry.taste_hooks()?;
  for page in pages {
    if let Some(reason) = taste.check_delivery_page(registry, None, home, session_id, page)? {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// The submitted Waiting on you pages that the taste gate checks. `submitted` and `stored` list the host files that the
/// items of the set and of the session's stored status link, one entry per item, in list order.
///
/// Each stored entry exempts one submitted entry for the same page, so a second item that links an old page is checked.
/// A submitted page is exempt only when its link is carried over and `modified` returns a time strictly before
/// `released`, the start of the running release. An error from `modified` keeps the page in the result.
fn gated_waiting_pages(
  submitted: &[PathBuf],
  stored: &[PathBuf],
  released: SystemTime,
  modified: impl Fn(&Path) -> io::Result<SystemTime>,
) -> Vec<PathBuf> {
  let mut carried: HashMap<&Path, usize> = HashMap::new();
  for page in stored {
    *carried.entry(page.as_path()).or_default() += 1;
  }
  submitted
    .iter()
    .filter(|page| {
      let unchanged = match carried.get_mut(page.as_path()) {
        Some(count) if *count > 0 => {
          *count -= 1;
          true
        }
        _ => false,
      };
      !(unchanged && predates(page, released, &modified))
    })
    .cloned()
    .collect()
}

/// Whether the file at `page` was last modified before `released`. A time that `modified` cannot read does not count,
/// so the page stays gated and its taste check reads the file.
fn predates(
  page: &Path,
  released: SystemTime,
  modified: impl Fn(&Path) -> io::Result<SystemTime>,
) -> bool {
  modified(page).is_ok_and(|time| time < released)
}

/// The modification time of the file at `page`.
fn modified_on_disk(page: &Path) -> io::Result<SystemTime> {
  fs::metadata(page).and_then(|metadata| metadata.modified())
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::ffi::OsStr;
  use std::fs::OpenOptions;
  use std::io::ErrorKind;
  use std::time::Duration;

  use serde_json::json;

  use super::*;

  /// The running release's start in these tests: a fixed fixture instant, with pages written before, at and after it.
  fn gate() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(3_600)
  }

  fn before() -> SystemTime {
    gate() - Duration::from_secs(1)
  }

  fn after() -> SystemTime {
    gate() + Duration::from_secs(1)
  }

  fn page(name: &str) -> PathBuf {
    PathBuf::from(format!("/sessions/session/{name}"))
  }

  /// The modification time of a page by its file name: old pages, a page at the instant, a page after it, and a page
  /// that cannot be read.
  fn modified_by_name(path: &Path) -> io::Result<SystemTime> {
    match path.file_name().and_then(OsStr::to_str) {
      Some("old.html" | "old-two.html" | "changed-to.html") => Ok(before()),
      Some("at-gate.html") => Ok(gate()),
      Some("after.html") => Ok(after()),
      _ => Err(io::Error::new(ErrorKind::NotFound, "no such page")),
    }
  }

  fn gated(submitted: &[&str], stored: &[&str]) -> Vec<PathBuf> {
    let submitted: Vec<PathBuf> = submitted.iter().map(|name| page(name)).collect();
    let stored: Vec<PathBuf> = stored.iter().map(|name| page(name)).collect();
    gated_waiting_pages(&submitted, &stored, gate(), modified_by_name)
  }

  #[test]
  fn an_unchanged_link_to_a_page_written_before_the_gate_is_exempt() {
    assert!(gated(&["old.html"], &["old.html"]).is_empty());
  }

  #[test]
  fn an_unchanged_link_to_a_page_written_at_the_gate_is_gated() {
    assert_eq!(gated(&["at-gate.html"], &["at-gate.html"]), vec![page("at-gate.html")]);
  }

  #[test]
  fn an_unchanged_link_to_a_page_written_after_the_gate_is_gated() {
    assert_eq!(gated(&["after.html"], &["after.html"]), vec![page("after.html")]);
  }

  #[test]
  fn an_added_link_to_an_old_page_is_gated() {
    assert_eq!(gated(&["old.html"], &[]), vec![page("old.html")]);
    assert_eq!(gated(&["old.html"], &["changed-to.html"]), vec![page("old.html")]);
  }

  #[test]
  fn a_changed_link_gates_the_new_page_and_not_the_old_one_it_replaced() {
    assert_eq!(gated(&["changed-to.html"], &["old.html"]), vec![page("changed-to.html")]);
  }

  #[test]
  fn an_unreadable_unchanged_link_is_gated_and_not_treated_as_old() {
    assert_eq!(gated(&["missing.html"], &["missing.html"]), vec![page("missing.html")]);
  }

  #[test]
  fn a_mixed_list_gates_only_the_pages_that_need_it_in_list_order() {
    assert_eq!(
      gated(&["old.html", "added.html", "after.html"], &["old.html", "after.html"]),
      vec![page("added.html"), page("after.html")]
    );
  }

  #[test]
  fn reordered_unchanged_old_links_are_exempt() {
    assert!(gated(&["old-two.html", "old.html"], &["old.html", "old-two.html"]).is_empty());
  }

  #[test]
  fn a_second_item_for_an_old_page_is_gated_while_the_first_stays_exempt() {
    assert_eq!(gated(&["old.html", "old.html"], &["old.html"]), vec![page("old.html")]);
  }

  #[test]
  fn the_on_disk_mtime_decides_each_unchanged_page() {
    let temp = tempfile::tempdir().unwrap();
    let mut links = Vec::new();
    for (name, modified) in [
      ("old.html", Some(before())),
      ("at-gate.html", Some(gate())),
      ("after.html", Some(after())),
      ("missing.html", None),
    ] {
      let path = temp.path().join(name);
      if let Some(modified) = modified {
        fs::write(&path, "<html></html>").unwrap();
        OpenOptions::new().write(true).open(&path).unwrap().set_modified(modified).unwrap();
      }
      links.push(path);
    }

    assert_eq!(
      gated_waiting_pages(&links, &links, gate(), modified_on_disk),
      vec![links[1].clone(), links[2].clone(), links[3].clone()]
    );
  }

  fn write_page(dir: &Path, name: &str, modified: SystemTime) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, "<html></html>").unwrap();
    OpenOptions::new().write(true).open(&path).unwrap().set_modified(modified).unwrap();
    path
  }

  /// The number of stored-status reads that a status set makes, asserting that the set gets `null` exactly when it reads
  /// nothing.
  fn stored_reads(needs_now: bool, submitted: &[PathBuf]) -> usize {
    let reads = Cell::new(0);
    let status = stored_status_for_set(
      needs_now,
      submitted,
      || Ok(gate()),
      || {
        reads.set(reads.get() + 1);
        Ok(json!({"web_status": null}))
      },
    )
    .unwrap();
    assert_eq!(status.is_null(), reads.get() == 0);
    reads.get()
  }

  #[test]
  fn the_stored_status_is_read_once_and_only_when_now_or_a_pre_gate_page_needs_it() {
    let temp = tempfile::tempdir().unwrap();
    let late = write_page(temp.path(), "late.html", after());
    let at_gate = write_page(temp.path(), "at-gate.html", gate());
    let missing = temp.path().join("missing.html");
    let old = write_page(temp.path(), "old.html", before());

    assert_eq!(stored_reads(false, &[late.clone(), at_gate.clone(), missing.clone()]), 0);
    assert_eq!(stored_reads(false, &[]), 0);
    assert_eq!(stored_reads(true, &[late.clone(), at_gate.clone(), missing]), 1);
    assert_eq!(stored_reads(false, &[late, old.clone()]), 1);
    assert_eq!(stored_reads(true, &[old]), 1);
  }
}
