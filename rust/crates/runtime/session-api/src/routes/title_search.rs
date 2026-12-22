//! The title phase of the sidebar search over HTTP. The answer holds the sessions whose name holds the query, in the
//! search columns the full answer uses. It runs no chat sweep. A worker among the rows reads its lifecycle state,
//! through the task-tree index and its history's tail.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, Request};
use axum::response::Response;
use charliebot_services::FeatureContext;

use super::compressed::search_response;
use super::title_state;
use crate::listing;
use crate::route_support::{blocking_store, store_error};
use crate::search;
use crate::sidebar::{self, SEARCH_ROW_FIELDS};

/// The title rows of `query`: the same rows, order and fields as the first part of the full answer. The request moves
/// in so the handler's future holds no borrow of it across the await, which a non-`Sync` body would refuse.
pub(super) async fn title_search(
  features: &FeatureContext,
  request: Request<Body>,
  query: String,
) -> Response {
  let store = Arc::clone(&features.store);
  let registry = Arc::clone(&features.hooks);
  let (rows, derived, sequence_fields) = match blocking_store(move || {
    let mut rows = search::search_titles(&store, &query)?;
    store.mark_archived_workers(&mut rows)?;
    let derived = sidebar::snapshot_sidebar_state(&store, &registry, &rows, SEARCH_ROW_FIELDS)?;
    let sequence_fields = store.sequence_listing_fields(&rows)?;
    Ok((rows, derived, sequence_fields))
  })
  .await
  {
    Ok(result) => result,
    Err(error) => return store_error(error),
  };
  // The state is kept under a token the full answer names back, so both answers paint their title rows alike.
  let token = title_state::remember(Arc::clone(&derived));
  match listing::search_columns_text(&features.store, &rows, &derived, &sequence_fields) {
    Ok(text) => {
      let mut response = search_response(&request, text.into_bytes());
      let value = HeaderValue::from_str(&token).expect("a token is hex, a hyphen and digits");
      response.headers_mut().insert(title_state::TITLE_STATE_HEADER, value);
      response
    }
    Err(error) => store_error(error),
  }
}
