//! Revision-bound task-tree pages used by the session listing route.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use charliebot_core::text_repr;
use charliebot_services::held_run_hooks::HeldRunReason;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::{Store, StoreError, StoreResult, TaskTreeRow};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize)]
struct SessionRow<'a> {
  id: &'a str,
  name: &'a str,
  profile: TaskProfile,
  task_parent_id: Option<&'a str>,
  task_state: &'a str,
  work_state: &'a str,
  /// Whether the row's own queued run can still start, beside `work_state`'s running verdict.
  has_queued_start: bool,
  archived: bool,
  child_count: usize,
  open_descendant_count: usize,
  running_descendant_count: usize,
  has_unread: bool,
  /// Present on a task with a held run: why its first held run waits, and the held runs it waits behind.
  #[serde(skip_serializing_if = "Option::is_none")]
  held_reason: Option<&'a str>,
}

/// One page rendered straight from the snapshot and the row values, without a JSON value tree in between.
///
/// The page carries strings, integers, booleans and nulls only. The orjson formatter differs from `serde_json`'s
/// writer only in float text, so the two writers produce the same bytes for this page.
#[derive(Serialize)]
struct TreePage<'a> {
  items: Vec<SessionRow<'a>>,
  next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct TreeCursor {
  r: String,
  a: String,
  i: String,
}

/// The last page this route rendered, keyed by the store's own page allocation.
///
/// The store serves a repeat page as the same `Arc` of rows and rebuilds it when a history moved. A matching
/// pointer names the page this body was rendered from. A page is a hundred rows, and the transport deflates every
/// body it sends. Rendering and serializing them again on each repeat request costs more than the identity check
/// that proves the page still holds.
struct TreePageBody {
  rows: Arc<Vec<TaskTreeRow>>,
  revision: String,
  body: Vec<u8>,
}

static TREE_PAGE_BODY: Mutex<Option<TreePageBody>> = Mutex::new(None);

/// One revision-bound keyset page from the task tree. `held` lists the held runs in queue order, as the caller read them:
/// a task with a held run carries the `held_reason` of its first held run.
pub fn tree_page(
  store: &Store,
  held: &[HeldRunReason],
  parent_id: Option<&str>,
  include_archived: bool,
  limit: usize,
  cursor: Option<&str>,
) -> StoreResult<Vec<u8>> {
  let index = store.task_tree_snapshot()?;
  if let Some(parent_id) = parent_id {
    index.meta(parent_id)?;
  }
  let revision = index.revision().to_string();
  let after = match cursor {
    Some(cursor) => {
      let (cursor_revision, cursor_time, cursor_id) = decode_cursor(cursor)?;
      if cursor_revision != revision {
        return Err(StoreError::conflict(vec![
          "task tree changed during pagination; refresh and re-paginate".into(),
        ]));
      }
      Some((cursor_time, cursor_id))
    }
    None => None,
  };
  let page = store.task_tree_page(
    &index,
    parent_id,
    include_archived,
    after.as_ref().map(|(time, id)| (*time, id.as_str())),
    limit,
  )?;
  // A held run's reason depends on the free disk space, which no history revision records. A page with a held run is
  // therefore rendered on each read, and only a page without one is memoized.
  if held.is_empty()
    && let Some(cached) =
      TREE_PAGE_BODY.lock().expect("tree page body mutex is not poisoned").as_ref()
    && Arc::ptr_eq(&cached.rows, &page.rows)
    && cached.revision == revision
  {
    return Ok(cached.body.clone());
  }
  let held_reasons = first_held_reasons(held);
  let mut last = None;
  let mut items = Vec::with_capacity(page.rows.len());
  for row in page.rows.iter() {
    let meta = index.meta(&row.session_id)?;
    last = Some((meta.created_at, meta.id.clone()));
    items.push(session_row(meta, row, held_reasons.get(meta.id.as_str()).copied()));
  }
  let next_cursor = if page.has_more {
    last.map(|(created_at, id)| encode_cursor(&revision, created_at, &id))
  } else {
    None
  };
  let body = serde_json::to_vec(&TreePage { items, next_cursor })
    .expect("a task-tree page serializes into a buffer");
  if held.is_empty() {
    *TREE_PAGE_BODY.lock().expect("tree page body mutex is not poisoned") =
      Some(TreePageBody { rows: Arc::clone(&page.rows), revision, body: body.clone() });
  }
  Ok(body)
}

/// The `held_reason` of each session's first held run. `held` is in queue order, so that run is the one that waited
/// longest among the session's held runs.
fn first_held_reasons(held: &[HeldRunReason]) -> HashMap<&str, &str> {
  let mut reasons = HashMap::new();
  for run in held {
    reasons.entry(run.session_id.as_str()).or_insert(run.held_reason.as_str());
  }
  reasons
}

fn session_row<'a>(
  meta: &'a SessionMetadata,
  row: &'a TaskTreeRow,
  held_reason: Option<&'a str>,
) -> SessionRow<'a> {
  SessionRow {
    id: &meta.id,
    name: &meta.name,
    profile: meta.profile,
    task_parent_id: meta.task_parent_id.as_deref(),
    task_state: &row.task_state,
    work_state: &row.work_state,
    has_queued_start: row.has_queued_start,
    archived: row.archived,
    child_count: row.child_count,
    open_descendant_count: row.open_descendant_count,
    running_descendant_count: row.running_descendant_count,
    has_unread: meta.has_unread,
    held_reason,
  }
}

fn encode_cursor(revision: &str, created_at: UtcDateTime, session_id: &str) -> String {
  let payload = json!({"r": revision, "a": created_at.to_isoformat_text(), "i": session_id});
  URL_SAFE_NO_PAD.encode(charliebot_compat::json::fast_json_bytes(&payload))
}

fn decode_cursor(cursor: &str) -> StoreResult<(String, UtcDateTime, String)> {
  let decoded = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| malformed_cursor(cursor))?;
  let payload: TreeCursor =
    serde_json::from_slice(&decoded).map_err(|_| malformed_cursor(cursor))?;
  let created_at = UtcDateTime::parse(&payload.a).map_err(|_| malformed_cursor(cursor))?;
  Ok((payload.r, created_at, payload.i))
}

fn malformed_cursor(cursor: &str) -> StoreError {
  StoreError::invalid(format!("malformed tree page cursor: {}", text_repr::str_repr(cursor)))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::{create_node, feature_context};
  use charliebot_store::metadata::TaskProfile;
  use serde_json::Value;

  #[tokio::test]
  async fn a_repeat_tree_page_body_is_rerendered_when_a_row_moves() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root = create_node(&features.store, "tree-body-root", None, TaskProfile::Manager).await;
    let child =
      create_node(&features.store, "tree-body-child", Some(&root.id), TaskProfile::Manager).await;
    let body = || tree_page(&features.store, &[], Some(&root.id), true, 100, None).unwrap();

    let first = body();
    assert_eq!(rendered_page(&first)["items"][0]["task_state"], "open");
    assert_eq!(body(), first, "a repeat page answers with the body the memo holds");

    features
      .store
      .append_chat_event(&child.id, json!({"type": "task_closed", "outcome": "completed"}))
      .await
      .unwrap();
    let moved = rendered_page(&body());
    assert_eq!(moved["items"][0]["task_state"], "completed", "a moved row renders a new body");
  }

  #[tokio::test]
  async fn a_repeat_tree_page_body_shows_each_unread_flip() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root = create_node(&features.store, "tree-unread-root", None, TaskProfile::Manager).await;
    let child =
      create_node(&features.store, "tree-unread-child", Some(&root.id), TaskProfile::Manager).await;
    let body = || tree_page(&features.store, &[], Some(&root.id), true, 100, None).unwrap();

    assert_eq!(rendered_page(&body())["items"][0]["has_unread"], false);
    features.store.mark_unread(&child.id).await.unwrap();
    assert_eq!(
      rendered_page(&body())["items"][0]["has_unread"],
      true,
      "an unread flip renders a new body"
    );
    features.store.mark_read_seen(&child.id, None).await.unwrap();
    assert_eq!(
      rendered_page(&body())["items"][0]["has_unread"],
      false,
      "a read flip renders a new body"
    );
  }

  #[tokio::test]
  async fn a_task_with_a_held_run_carries_its_first_held_reason_and_an_idle_task_carries_none() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root = create_node(&features.store, "tree-held-root", None, TaskProfile::Manager).await;
    let held =
      create_node(&features.store, "tree-held-child", Some(&root.id), TaskProfile::Manager).await;
    let idle =
      create_node(&features.store, "tree-idle-child", Some(&root.id), TaskProfile::Manager).await;
    let reasons = [
      HeldRunReason {
        session_id: held.id.clone(),
        run_id: "run-first".to_string(),
        held_reason: "first held reason".to_string(),
      },
      HeldRunReason {
        session_id: held.id.clone(),
        run_id: "run-second".to_string(),
        held_reason: "second held reason".to_string(),
      },
    ];

    let page = rendered_page(
      &tree_page(&features.store, &reasons, Some(&root.id), true, 100, None).unwrap(),
    );
    let row = |id: &str| {
      page["items"]
        .as_array()
        .expect("a page carries items")
        .iter()
        .find(|row| row["id"].as_str() == Some(id))
        .cloned()
    };
    assert_eq!(row(&held.id).expect("the held task is listed")["held_reason"], "first held reason");
    assert!(
      row(&idle.id).expect("the idle task is listed").get("held_reason").is_none(),
      "a task without a held run carries no held_reason"
    );
  }

  #[tokio::test]
  async fn a_held_reason_is_read_on_each_page_and_the_memo_serves_only_a_page_without_one() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root = create_node(&features.store, "tree-memo-root", None, TaskProfile::Manager).await;
    let child =
      create_node(&features.store, "tree-memo-child", Some(&root.id), TaskProfile::Manager).await;
    let body = |held: &[HeldRunReason]| {
      rendered_page(&tree_page(&features.store, held, Some(&root.id), true, 100, None).unwrap())
    };
    let reasons = [HeldRunReason {
      session_id: child.id.clone(),
      run_id: "run-1".to_string(),
      held_reason:
        "low disk: 9.6 GiB free, a start needs 10.5 GiB; 0 held runs ahead; checked every 5 minutes"
          .to_string(),
    }];

    assert!(body(&[])["items"][0].get("held_reason").is_none());
    assert_eq!(body(&reasons)["items"][0]["held_reason"], reasons[0].held_reason.as_str());
    assert!(
      body(&[])["items"][0].get("held_reason").is_none(),
      "a page without held runs does not keep the reason of an earlier read"
    );
  }

  #[tokio::test]
  async fn a_tree_page_builds_one_revision_index_and_visits_each_row_descendant_once() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root = create_node(&features.store, "tree-root", None, TaskProfile::Manager).await;
    let first =
      create_node(&features.store, "tree-first", Some(&root.id), TaskProfile::Manager).await;
    create_node(&features.store, "tree-second", Some(&root.id), TaskProfile::Manager).await;
    create_node(&features.store, "tree-grandchild", Some(&first.id), TaskProfile::Manager).await;
    features.store.invalidate_tree_index();

    let index_builds_before = features.store.task_tree_index_build_count();
    let tail_reads_before = features.store.task_state_tail_read_count();
    let activity_calls_before = features.store.task_tree_activity_call_count();
    tree_page(&features.store, &[], Some(&root.id), true, 20, None).unwrap();

    assert_eq!(features.store.task_tree_index_build_count() - index_builds_before, 1);
    assert!(features.store.task_state_tail_read_count() - tail_reads_before <= 4);
    assert_eq!(features.store.task_tree_activity_call_count() - activity_calls_before, 3);
    let after_first_page = features.store.task_tree_index_build_count();
    let after_first_tail_reads = features.store.task_state_tail_read_count();
    tree_page(&features.store, &[], Some(&root.id), true, 20, None).unwrap();
    assert_eq!(features.store.task_tree_index_build_count(), after_first_page);
    assert_eq!(features.store.task_state_tail_read_count(), after_first_tail_reads);
  }

  #[tokio::test]
  async fn a_tree_page_computes_only_the_rows_it_returns() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root = create_node(&features.store, "tree-root", None, TaskProfile::Manager).await;
    for index in 0..5 {
      create_node(
        &features.store,
        &format!("tree-child-{index}"),
        Some(&root.id),
        TaskProfile::Manager,
      )
      .await;
    }
    features.store.invalidate_tree_index();

    let all = tree_page(&features.store, &[], Some(&root.id), true, 100, None).unwrap();
    let expected = page_ids(&rendered_page(&all));

    let activity_calls_before = features.store.task_tree_activity_call_count();
    let first =
      rendered_page(&tree_page(&features.store, &[], Some(&root.id), true, 2, None).unwrap());
    assert_eq!(
      features.store.task_tree_activity_call_count() - activity_calls_before,
      3,
      "a two-row page computes its rows and the one row that proves another follows, not every child"
    );
    assert_eq!(page_ids(&first), expected[..2]);
    let cursor = first["next_cursor"].as_str().expect("a further row follows the page").to_string();

    let second = rendered_page(
      &tree_page(&features.store, &[], Some(&root.id), true, 100, Some(&cursor)).unwrap(),
    );
    assert_eq!(page_ids(&second), expected[2..]);
    assert!(second["next_cursor"].is_null());
  }

  fn rendered_page(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("a task-tree page renders JSON")
  }

  fn page_ids(page: &Value) -> Vec<String> {
    page["items"]
      .as_array()
      .expect("a page carries items")
      .iter()
      .map(|row| row["id"].as_str().expect("a row carries its id").to_string())
      .collect()
  }

  #[tokio::test]
  async fn a_tree_page_leaves_the_events_cache_unchanged() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root = create_node(&features.store, "tree-root", None, TaskProfile::Manager).await;
    let first =
      create_node(&features.store, "tree-first", Some(&root.id), TaskProfile::Manager).await;
    let second =
      create_node(&features.store, "tree-second", Some(&root.id), TaskProfile::Manager).await;
    let grandchild =
      create_node(&features.store, "tree-grandchild", Some(&first.id), TaskProfile::Manager).await;
    for session_id in [&root.id, &first.id, &second.id, &grandchild.id] {
      features
        .store
        .append_chat_event(session_id, json!({"type": "user", "content": "hello"}))
        .await
        .unwrap();
      features.store.clear_chat_events_cache(session_id);
    }
    let cached_before = features.store.events_cache_totals();

    tree_page(&features.store, &[], Some(&root.id), true, 20, None).unwrap();
    tree_page(&features.store, &[], None, true, 20, None).unwrap();

    assert_eq!(
      features.store.events_cache_totals(),
      cached_before,
      "a tree page reads no history into the cache"
    );
  }

  #[test]
  fn tree_cursor_round_trips_and_keeps_datetime_text() {
    let created_at = UtcDateTime::parse("2026-01-02T03:04:05Z").unwrap();
    let cursor = encode_cursor("revision", created_at, "synthetic-session");
    let (revision, parsed, id) = decode_cursor(&cursor).unwrap();
    assert_eq!(revision, "revision");
    assert_eq!(parsed, created_at);
    assert_eq!(id, "synthetic-session");
  }

  #[test]
  fn malformed_tree_cursors_are_invalid_requests() {
    let error = decode_cursor("bad cursor").unwrap_err();
    assert_eq!(error.status_code(), Some(400));
    assert_eq!(error.to_string(), "malformed tree page cursor: 'bad cursor'");
  }
}
