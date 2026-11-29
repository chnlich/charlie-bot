//! The compact sidebar listing and its kept compressed form.

use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::Request;
use axum::response::Response;
use charliebot_compat::compression::{
  CachedEncoding, CompressedEncoding, ResponseEncoding, gzip_memoized_body, json_bytes_response, zstd_dynamic_body,
};
use charliebot_store::Store;

use crate::listing::page_rows::{LISTING_PROJECTION, PageRows, PageRowsMemo, PageRowsScope, RowSchema, page_json_text};

/// A sidebar listing's column text and its kept compressed form.
///
/// The Workspace filter refetches the listing on every session or task-tree change, and the page already carries the
/// same rows in the column form [`active_page_json_text`] writes. The compact response serves that text in place of a
/// row array. The row texts it joins are the page's own fields, so the sidebar decodes it with the same
/// `expandSessionColumns` the page's inline listing takes. Its compression memo reuses the previous body while the text
/// keeps its allocation, and the row memo re-renders only the rows a corpus change moved.
///
/// One memo serves one form. The session-move picker reads four fields of the same corpus, so it asks for that form
/// through a memo of its own and leaves the Workspace's columns untouched. The first-screen form keeps a memo of its
/// own too. The sidebar asks for it on every filter switch, and a request pair that alternated the two forms would
/// re-render the full listing each time.
#[derive(Default)]
pub struct CompactListingMemo {
  rows: PageRowsMemo,
  pub(super) body: Mutex<Option<CompactListingBody>>,
  screen_rows: PageRowsMemo,
  screen_body: Mutex<Option<CompactListingBody>>,
}

pub(super) struct CompactListingBody {
  text: Arc<String>,
  pub(super) compressed: Option<CachedEncoding>,
}

/// The row schema and projection one compact listing serves.
#[derive(Clone, Copy)]
pub enum ListingForm {
  /// The Workspace's column form, which the sidebar decodes into the rows the full listing sends.
  Sidebar,
  /// The session-move picker's four columns.
  Move,
}

impl ListingForm {
  fn schema(self) -> RowSchema {
    match self {
      Self::Sidebar => RowSchema::Listing,
      Self::Move => RowSchema::Move,
    }
  }
}

impl CompactListingMemo {
  /// The compact listing for this corpus, compressed when the request negotiates gzip or zstd.
  ///
  /// `screen` answers the rows the sidebar paints before the reader expands a group, with each group's whole row
  /// count under `$screen`. The reader who expands one asks for the full form. `active` names the session the page
  /// shows, whose root the first screen keeps visible whatever its rank in the list.
  pub fn response(
    &self,
    request: &Request<Body>,
    store: &Store,
    page: &PageRows,
    form: ListingForm,
    screen: bool,
    active: Option<&str>,
  ) -> Response {
    let (scope, rows_memo, body_memo) = if screen {
      (PageRowsScope::FirstScreen { active }, &self.screen_rows, &self.screen_body)
    } else {
      (PageRowsScope::EveryRow, &self.rows, &self.body)
    };
    let text = match page_json_text(store, page, None, scope, rows_memo, LISTING_PROJECTION, form.schema()) {
      Ok(text) => text,
      Err(error) => return charliebot_compat::responses::internal_error("RuntimeError", error.to_string()),
    };
    let Some(coding) = ResponseEncoding::for_request(request.headers()).compressed() else {
      return json_bytes_response(Bytes::copy_from_slice(text.as_bytes()), None);
    };
    let mut body = body_memo.lock().expect("the compact listing memo mutex is not poisoned");
    if !body.as_ref().is_some_and(|cached| Arc::ptr_eq(&cached.text, &text)) {
      *body = Some(CompactListingBody { text: Arc::clone(&text), compressed: None });
    }
    let cached = body.as_ref().expect("compact listing body was just populated");
    if let Some(compressed) = CachedEncoding::held(&cached.compressed, coding) {
      return json_bytes_response(compressed, Some(coding));
    }
    // The compression runs with the memo's lock released; the form is kept only while the memo holds this text.
    drop(body);
    let compressed = Bytes::from(match coding {
      CompressedEncoding::Gzip => gzip_memoized_body(text.as_bytes()),
      CompressedEncoding::Zstd => zstd_dynamic_body(text.as_bytes()),
    });
    let mut body = body_memo.lock().expect("the compact listing memo mutex is not poisoned");
    let compressed = match body.as_mut().filter(|cached| Arc::ptr_eq(&cached.text, &text)) {
      Some(cached) => CachedEncoding::keep(&mut cached.compressed, coding, compressed),
      None => compressed,
    };
    json_bytes_response(compressed, Some(coding))
  }
}
