//! `find=true` on the search route: the answer `session find` prints.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::responses;
use charliebot_services::FeatureContext;
use charliebot_store::StoreResult;
use charliebot_store::metadata::{HAS_RUNNING_TASKS, SessionStatus};
use serde_json::{Value, json};

use crate::api::{FindAnswer, FindMatch};
use crate::find;
use crate::route_support::{blocking_store, store_error};
use crate::search::SearchRun;
use crate::sidebar::{self, SEARCH_ROW_FIELDS};

pub(super) async fn find_search(
  features: &FeatureContext,
  query: String,
  titles_phase: bool,
) -> Response {
  if query.is_empty() {
    return responses::json(
      StatusCode::UNPROCESSABLE_ENTITY,
      &json!({"detail": "find needs a text to search for"}),
    );
  }
  let store = Arc::clone(&features.store);
  let registry = Arc::clone(&features.hooks);
  let run = SearchRun::find();
  let _caller = run.caller_guard();
  let answer = blocking_store(move || -> StoreResult<FindAnswer> {
    let found = if titles_phase {
      find::find_names_and_goals(&store, &query)?
    } else {
      let found = find::find_chat_text(&store, &query, &run);
      run.log_if_stopped();
      found?
    };
    let mut rows: Vec<_> = found.rows.iter().map(|row| Arc::clone(&row.meta)).collect();
    store.mark_archived_workers(&mut rows)?;
    let derived = sidebar::snapshot_sidebar_state(&store, &registry, &rows, SEARCH_ROW_FIELDS)?;
    let matches = rows
      .iter()
      .zip(found.rows)
      .map(|(meta, row)| {
        let running = derived
          .get(&meta.id)
          .and_then(|fields| fields.get(HAS_RUNNING_TASKS))
          .and_then(Value::as_bool)
          .unwrap_or(false);
        let state = if meta.status == SessionStatus::Archived {
          "archived"
        } else if running {
          "running"
        } else {
          "idle"
        };
        FindMatch {
          id: meta.id.clone(),
          name: meta.name.clone(),
          state: state.to_string(),
          created_at: meta.created_at.to_str(),
          text: row.text,
        }
      })
      .collect();
    Ok(FindAnswer { matches, total: found.total, more: found.more, left_out: found.left_out })
  })
  .await;
  match answer {
    Ok(answer) => {
      responses::json(StatusCode::OK, &serde_json::to_value(answer).expect("a find answer is JSON"))
    }
    Err(error) => store_error(error),
  }
}
