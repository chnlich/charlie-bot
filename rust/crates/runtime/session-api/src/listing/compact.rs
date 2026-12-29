//! The compact sidebar listing and its kept compressed form.

use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::Request;
use axum::response::Response;
use charliebot_compat::brotli_form;
use charliebot_compat::compression::{
  CompressedEncoding, ResponseEncoding, coded_entity_tag, coded_response, entity_tag,
  gzip_memoized_body, json_bytes_response, zstd_dynamic_body,
};
use charliebot_compat::kept_form::{self, CachedEncoding};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_store::Store;
use charliebot_store::request_probe::Lap;

use crate::listing::page_rows::{
  LISTING_PROJECTION, PageRows, PageRowsMemo, PageRowsScope, RowSchema, page_json_text,
};

/// A sidebar listing's column text and its kept compressed form.
///
/// The Workspace filter refetches the listing on every session or task-tree change, and the page already carries the
/// same rows in the column form [`active_page_json_text_timed`] writes. The compact response serves that text in place of a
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
  /// The text's entity tag, hashed once when the text enters the memo.
  tag: String,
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
  /// The compact listing for this corpus, compressed when the request negotiates brotli, zstd or gzip.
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
    let text = match page_json_text(
      store,
      page,
      None,
      scope,
      rows_memo,
      LISTING_PROJECTION,
      form.schema(),
      None,
    ) {
      Ok(text) => text,
      Err(error) => {
        return charliebot_compat::responses::internal_error("RuntimeError", error.to_string());
      }
    };
    let Some(coding) = ResponseEncoding::for_request(request.headers()).compressed() else {
      return json_bytes_response(Bytes::copy_from_slice(text.as_bytes()));
    };
    let _compressing = Lap::start(|p| &mut p.body_compress);
    let (compressed, tag) = kept_listing_form(body_memo, &text, coding, |plain| match coding {
      CompressedEncoding::Gzip => gzip_memoized_body(plain),
      CompressedEncoding::Zstd => zstd_dynamic_body(plain),
      CompressedEncoding::Brotli => brotli_form::memo_body(plain),
    });
    coded_response(APPLICATION_JSON, compressed, coding, &tag)
  }
}

/// The compressed form of one compact listing text and the form's entity tag: the form `body_memo` holds for it, or
/// `compress`'s output kept under it. The text's tag is hashed under the memo's lock once, when the text enters the
/// memo. The compression runs with the memo's lock released; the form is kept only while the memo holds this text.
fn kept_listing_form(
  body_memo: &Mutex<Option<CompactListingBody>>,
  text: &Arc<String>,
  coding: CompressedEncoding,
  compress: impl FnOnce(&[u8]) -> Vec<u8>,
) -> (Bytes, String) {
  let mut tag = String::new();
  let form = kept_form::serve(
    body_memo,
    Arc::clone(text),
    |body, text| {
      if !body.as_ref().is_some_and(|cached| Arc::ptr_eq(&cached.text, text)) {
        *body = Some(CompactListingBody {
          text: Arc::clone(text),
          tag: entity_tag(text.as_bytes()),
          compressed: None,
        });
      }
      let cached = body.as_ref().expect("compact listing body was just populated");
      tag = coded_entity_tag(&cached.tag, coding);
      CachedEncoding::held(&cached.compressed, coding)
    },
    |text| compress(text.as_bytes()),
    |body, text, bytes| match body.as_mut().filter(|cached| Arc::ptr_eq(&cached.text, &text)) {
      Some(cached) => CachedEncoding::keep(&mut cached.compressed, coding, bytes),
      None => bytes,
    },
  );
  (form, tag)
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use charliebot_compat::compression::{
    CompressedEncoding, coded_entity_tag, entity_tag, gzip_memoized_body,
  };

  use super::{CompactListingBody, kept_listing_form};

  #[test]
  fn the_compact_form_compresses_with_the_memo_unlocked_and_keeps_it() {
    let body_memo: Mutex<Option<CompactListingBody>> = Mutex::new(None);
    let text = Arc::new("{\"rows\":[1,2,3]}".to_string());
    let (form, tag) = kept_listing_form(&body_memo, &text, CompressedEncoding::Gzip, |plain| {
      assert!(body_memo.try_lock().is_ok(), "the memo lock is free while the form compresses");
      gzip_memoized_body(plain)
    });
    assert_eq!(form.as_ref(), gzip_memoized_body(text.as_bytes()).as_slice());
    assert_eq!(tag, coded_entity_tag(&entity_tag(text.as_bytes()), CompressedEncoding::Gzip));
    let (repeat, repeat_tag) =
      kept_listing_form(&body_memo, &text, CompressedEncoding::Gzip, |_| {
        panic!("the kept form answers the repeat without compressing")
      });
    assert_eq!(repeat, form);
    assert_eq!(repeat_tag, tag);
  }
}
