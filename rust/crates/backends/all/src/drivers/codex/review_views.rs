//! The image views that a Codex review run records: each view is an `ImageView` item in the rollout of the run's
//! thread.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::event_types::CODEX_EVENT_MSG;
use charliebot_services::backend::ViewImageReader;
use charliebot_services::usage::CODEX_THREAD_STARTED;
use serde_json::Value;
use url::Url;

use super::rollout;

/// The reader that the codex backend type registers for its review runs.
pub const REVIEW_VIEWS: ViewImageReader = ViewImageReader(view_paths);

/// The payload type of a Codex rollout event that carries one completed item, and the item type that records an image
/// view.
const ITEM_COMPLETED: &str = "item_completed";
const IMAGE_VIEW_ITEM: &str = "ImageView";

/// The images that the newest rollout of the thread of `record` under `codex_home` records as viewed. A failed view
/// writes no `ImageView` item, so every item is a successful read.
fn view_paths(codex_home: &Path, record: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let thread_id = record_thread_id(record)?;
  let sessions = codex_home.join(rollout::CODEX_SESSIONS_DIR_NAME);
  let newest = rollout::newest_rollout(&sessions, &thread_id)?.with_context(|| {
    format!("no Codex rollout of thread {thread_id} under {}", sessions.display())
  })?;
  let text = fs::read_to_string(&newest)
    .with_context(|| format!("cannot read the rollout {}", newest.display()))?;
  let mut paths = Vec::new();
  for line in text.lines().filter(|line| !line.trim().is_empty()) {
    let event: Value = serde_json::from_str(line)
      .with_context(|| format!("a line of the rollout {} is not JSON", newest.display()))?;
    let payload = event.get("payload");
    let is_view = event.get("type").and_then(Value::as_str) == Some(CODEX_EVENT_MSG)
      && payload.and_then(|payload| payload.get("type")).and_then(Value::as_str)
        == Some(ITEM_COMPLETED)
      && payload.and_then(|payload| payload.pointer("/item/type")).and_then(Value::as_str)
        == Some(IMAGE_VIEW_ITEM);
    if !is_view {
      continue;
    }
    let url = payload
      .and_then(|payload| payload.pointer("/item/path"))
      .and_then(Value::as_str)
      .with_context(|| format!("an ImageView item of {} names no path", newest.display()))?;
    let path = Url::parse(url)
      .with_context(|| format!("an ImageView path of {} is not a URL: {url}", newest.display()))?
      .to_file_path()
      .map_err(|()| {
        anyhow::anyhow!("an ImageView path of {} is not a file URL: {url}", newest.display())
      })?;
    paths.push(path);
  }
  Ok(paths)
}

/// The thread id that a Codex record names in its `thread.started` event. The event is written when the run starts, so the
/// id is readable while the run is still running; the run's metadata gets its `native_session_id` only when it ends.
fn record_thread_id(record: &Path) -> anyhow::Result<String> {
  let text = fs::read_to_string(record)
    .with_context(|| format!("cannot read the review record {}", record.display()))?;
  for line in text.lines().filter(|line| !line.trim().is_empty()) {
    let event: Value = serde_json::from_str(line)
      .with_context(|| format!("a line of the review record {} is not JSON", record.display()))?;
    if event.get("type").and_then(Value::as_str) == Some(CODEX_THREAD_STARTED) {
      return event.get("thread_id").and_then(Value::as_str).map(str::to_string).with_context(
        || format!("the thread.started event of {} names no thread_id", record.display()),
      );
    }
  }
  bail!("the review record {} holds no thread.started event", record.display())
}
