//! The record of one page cold read: a `cold_read_check` event in the page's session, named `page`, that carries the
//! page's path, the id of the read and the codes its CODES line lists. The page gate counts these records (`taste`'s
//! `page_rounds`). Both writers share one writer: the foreground `artifact check` of a worker session, through the
//! route below (`record_check`), and the delegated cold-read child, when it completes in the manager's session
//! (`record_run`).

use std::fs;
use std::path::Path;

use anyhow::Context;
use charliebot_core::config::sessions_dir_in;
use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_services::FeatureContext;
use serde_json::json;
use uuid::Uuid;

use crate::cold_read;
use crate::cold_read_shorthand;
use crate::reader_vocabulary;

/// The route that records a cold read; the web reply feature serves it.
pub const COLD_READ_CHECK_PATH: &str = "/api/internal/web/cold-read-check";
/// The opening of a cold-read child's task description, before the page's path. The page gate finds a page's cold-read
/// children by it.
pub const DESCRIPTION_PREFIX: &str = "cold read of ";
/// The event field that holds the page's absolute path.
pub const PAGE_FIELD: &str = "page";
/// The event field that holds the id of the read: the cold-read run that made it, or a fresh id for a foreground check.
pub const READ_ID_FIELD: &str = "read_id";
/// The event field that holds the codes the answer's CODES line lists.
pub const FINDINGS_FIELD: &str = "findings";

/// Records the read that cold-read run `run_id` made of the page at `page`, in `session_id`. The run's replay writes
/// the same record again, and the two-reads gate counts a run's read once.
pub async fn record_run(
  features: &FeatureContext,
  session_id: &str,
  page: &str,
  run_id: &str,
  backend: &str,
  answer: &str,
) -> anyhow::Result<()> {
  write_read(features, session_id, page, run_id, backend, answer).await
}

/// Records one foreground check of the page at `page` in `session_id`. Each check is a read of its own, so it takes a
/// fresh read id: two checks with the same answer count as two reads.
pub async fn record_check(
  features: &FeatureContext,
  session_id: &str,
  page: &str,
  backend: &str,
  answer: &str,
) -> anyhow::Result<()> {
  write_read(features, session_id, page, &Uuid::new_v4().to_string(), backend, answer).await
}

/// Writes one read record: the read id, the page, the backend and whole `answer`, with the codes the CODES line lists,
/// other than the reader's known terms, as `findings`. An answer without that line is refused, so no record holds a
/// read the gate cannot judge.
async fn write_read(
  features: &FeatureContext,
  session_id: &str,
  page: &str,
  read_id: &str,
  backend: &str,
  answer: &str,
) -> anyhow::Result<()> {
  let known = reader_vocabulary::known_terms_of_server(features)?;
  let codes = cold_read_shorthand::unknown_codes_of(answer, &known)?;
  let event = json!({
    "type": COLD_READ_CHECK,
    "content": "Cold read of a page",
    "name": cold_read::PAGE,
    PAGE_FIELD: page,
    READ_ID_FIELD: read_id,
    "backend": backend,
    "answer": answer,
    FINDINGS_FIELD: codes,
  });
  features.store.persist_and_broadcast(session_id, event).await?;
  Ok(())
}

/// The session that holds `page`, which is the session whose directory contains the file, and so the session that holds
/// the page's reads. `None` for a page outside the sessions directory, since no session holds it.
pub fn owning_session(home: &Path, page: &Path) -> anyhow::Result<Option<String>> {
  let sessions = sessions_dir_in(home);
  if !sessions.is_dir() {
    return Ok(None);
  }
  let sessions = fs::canonicalize(&sessions)?;
  let page =
    fs::canonicalize(page).with_context(|| format!("could not resolve {}", page.display()))?;
  let Ok(inside) = page.strip_prefix(&sessions) else {
    return Ok(None);
  };
  Ok(
    inside
      .components()
      .next()
      .and_then(|component| component.as_os_str().to_str())
      .map(str::to_string),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_page_belongs_to_the_session_whose_directory_holds_it() {
    let home = tempfile::tempdir().expect("a temporary home");
    let artifacts = home.path().join("sessions").join("s-1").join("artifacts");
    fs::create_dir_all(&artifacts).expect("the artifacts directory");
    let inside = artifacts.join("plan_a.html");
    fs::write(&inside, "<p>a page</p>").expect("a page");
    let outside = home.path().join("loose.html");
    fs::write(&outside, "<p>a page</p>").expect("a page");
    assert_eq!(owning_session(home.path(), &inside).expect("the owner").as_deref(), Some("s-1"));
    assert_eq!(owning_session(home.path(), &outside).expect("the owner"), None);
  }
}
