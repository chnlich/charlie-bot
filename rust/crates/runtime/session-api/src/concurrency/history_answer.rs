//! The history answer: the body one bucket built with its compressed form, the memo that keeps it, and the response
//! that serves it.

use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::compression::coded_entity_tag;
use charliebot_compat::kept_form::CachedEncoding;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::ACCEPT_ENCODING;
use charliebot_store::run_records::RunRecord;
use time::OffsetDateTime;

/// A home's run records, shared by every request the memo answers.
pub(super) type RunRecords = Arc<Vec<(String, RunRecord)>>;

pub(super) struct HistoryAnswer {
  pub(super) body: Bytes,
  pub(super) compressed: Option<CachedEncoding>,
  pub(super) tag: String,
}

/// The history response, carrying the compressed form when the handler built one for a client that negotiated it.
///
/// A body too small to compress stays plain, as the transport's own rule has it. The compressed form is another
/// representation of the body, so it takes the body's tag with its coding's name (RFC 9110 section 8.8.3).
pub(super) fn history_response(answer: HistoryAnswer) -> Response {
  let builder =
    Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, APPLICATION_JSON);
  let (builder, served) = match answer.compressed {
    Some(compressed) => {
      let builder = builder
        .header(header::ETAG, coded_entity_tag(&answer.tag, compressed.encoding))
        .header(header::CONTENT_ENCODING, compressed.encoding.content_encoding())
        .header(header::VARY, ACCEPT_ENCODING)
        .header(header::CONTENT_LENGTH, compressed.bytes.len());
      (builder, compressed.bytes)
    }
    None => {
      let builder =
        builder.header(header::ETAG, answer.tag).header(header::CONTENT_LENGTH, answer.body.len());
      (builder, answer.body)
    }
  };
  builder.body(Body::from(served)).expect("the history response builds")
}

/// The body that last bucket built, with the inputs whose identities still name it.
///
/// A body's points stand on the buckets' fixed boundaries, so every request inside one bucket builds the same body
/// from the same run records. The entry holds that body and, once a compressed client asks, one compressed form. A
/// request the entry answers takes its `Bytes` without a sweep, a body build or re-compression unless the coding
/// switched. The records' identity is part of the key, because a run record written outside the store moves the record
/// set without moving the record generation.
pub(super) struct HistoryMemo {
  pub(super) range: &'static str,
  pub(super) records: RunRecords,
  pub(super) to: OffsetDateTime,
  pub(super) tag: String,
  pub(super) body: Bytes,
  pub(super) compressed: Option<CachedEncoding>,
}

#[cfg(test)]
mod tests;
