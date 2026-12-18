//! The title phase of the sidebar search over HTTP. The answer holds the sessions whose name holds the query, in the
//! search columns the full answer uses, and reads no chat file.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use charliebot_services::FeatureContext;

use super::compressed::search_response;
use crate::listing;
use crate::route_support::{blocking_store, store_error};
use crate::search;
use crate::sidebar::{self, SidebarFields};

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
    let rows = search::search_titles(&store, &query)?;
    let derived = sidebar::snapshot_sidebar_state(
      &store,
      &registry,
      &rows,
      SidebarFields { running: true, trigger: true, plan: true, waiting: true },
    )?;
    let sequence_fields = store.sequence_listing_fields(&rows)?;
    Ok((rows, derived, sequence_fields))
  })
  .await
  {
    Ok(result) => result,
    Err(error) => return store_error(error),
  };
  match listing::search_columns_text(&features.store, &rows, &derived, &sequence_fields) {
    Ok(text) => search_response(&request, text.into_bytes()),
    Err(error) => store_error(error),
  }
}
