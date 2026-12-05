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
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::response::field;
use charliebot_compat::file_urls;
use charliebot_core::event_types;
use charliebot_registry::{FeatureContext, Registry};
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
  features.registry.taste_hooks()?.check_delivery_text(
    &*features.registry,
    Some(features.store.as_ref()),
    home,
    session_id,
    text,
  )
}

/// The instant the taste gate went live: `2026-12-05T13:26:41Z` (`1_796_477_201` Unix seconds), the `scheduler_started`
/// event of Switch 53 in the server log. A page whose file was written before this instant predates the gate. A
/// `web status set` does not gate such a page again when its link is carried over unchanged, so a set that changes
/// only Now or Remaining is not refused for an old page.
static TASTE_GATE_LIVE_AT: LazyLock<SystemTime> =
  LazyLock::new(|| SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_477_201));

/// The instant the status taste gate went live.
pub(crate) fn taste_gate_live_at() -> SystemTime {
  *TASTE_GATE_LIVE_AT
}

/// The refusal for the submitted Waiting on you pages of a status set, given the session's stored status `current` from
/// `status_read`, or `None` when no selected page is refused. Pages that `gated_waiting_pages_on_disk` exempts are not
/// checked.
pub(crate) fn waiting_refusal(
  registry: &Registry,
  home: &Path,
  session_id: &str,
  submitted: &[PathBuf],
  current: &Value,
) -> Result<Option<String>, CliExit> {
  let stored = waiting_pages(field(current, event_types::WEB_STATUS)?.get(WAITING_FIELD))?;
  let gated = gated_waiting_pages_on_disk(submitted, &stored);
  check_taste_pages(registry, home, session_id, &gated).map_err(|error| CliExit::error(format!("{error:#}")))
}

/// The host files that the items of a `waiting` list link, in list order. A missing or null list names no page.
pub(crate) fn waiting_pages(waiting: Option<&Value>) -> Result<Vec<PathBuf>, CliExit> {
  let mut pages = Vec::new();
  for item in waiting.and_then(Value::as_array).into_iter().flatten() {
    if let Some(page) = file_urls::host_file(item.get("link").and_then(Value::as_str)).map_err(CliExit::error)? {
      pages.push(page);
    }
  }
  Ok(pages)
}

/// The first page that the taste hooks refuse, with the hooks' reason, or `None` when every page may go out.
pub(crate) fn check_taste_pages(
  registry: &Registry,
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
/// `gate_live_at`. An error from `modified` keeps the page in the result.
fn gated_waiting_pages(
  submitted: &[PathBuf],
  stored: &[PathBuf],
  gate_live_at: SystemTime,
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
      !(unchanged && modified(page.as_path()).is_ok_and(|time| time < gate_live_at))
    })
    .cloned()
    .collect()
}

/// The submitted Waiting on you pages that the taste gate checks, with each page's modification time read from its file.
pub(crate) fn gated_waiting_pages_on_disk(submitted: &[PathBuf], stored: &[PathBuf]) -> Vec<PathBuf> {
  gated_waiting_pages(submitted, stored, taste_gate_live_at(), |page| {
    fs::metadata(page).and_then(|metadata| metadata.modified())
  })
}

#[cfg(test)]
mod tests {
  use std::ffi::OsStr;
  use std::fs::OpenOptions;

  use super::*;

  fn gate() -> SystemTime {
    taste_gate_live_at()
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
      _ => Err(io::Error::new(io::ErrorKind::NotFound, "no such page")),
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

    assert_eq!(gated_waiting_pages_on_disk(&links, &links), vec![links[1].clone(), links[2].clone(), links[3].clone()]);
  }
}
