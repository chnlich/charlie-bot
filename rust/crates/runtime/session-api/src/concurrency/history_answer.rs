//! The history answer type and the response that serves it.

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::compression::{CachedEncoding, coded_entity_tag};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::ACCEPT_ENCODING;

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
  let builder = Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, APPLICATION_JSON);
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
      let builder = builder.header(header::ETAG, answer.tag).header(header::CONTENT_LENGTH, answer.body.len());
      (builder, answer.body)
    }
  };
  builder.body(Body::from(served)).expect("the history response builds")
}
