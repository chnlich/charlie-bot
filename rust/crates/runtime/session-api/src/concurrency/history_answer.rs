//! The history answer type and the response that serves it.

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::compression::CachedEncoding;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::ACCEPT_ENCODING;

pub(super) struct HistoryAnswer {
  pub(super) body: Bytes,
  pub(super) compressed: Option<CachedEncoding>,
  pub(super) tag: String,
}

/// The history response, carrying the compressed form when the handler built one for a client that negotiated it.
///
/// A body too small to compress stays plain, as the transport's own rule has it.
pub(super) fn history_response(answer: HistoryAnswer) -> Response {
  let mut builder = Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, APPLICATION_JSON)
    .header(header::ETAG, answer.tag);
  let served = match answer.compressed {
    Some(compressed) => {
      builder = builder
        .header(header::CONTENT_ENCODING, compressed.encoding.content_encoding())
        .header(header::VARY, ACCEPT_ENCODING)
        .header(header::CONTENT_LENGTH, compressed.bytes.len());
      compressed.bytes
    }
    None => {
      builder = builder.header(header::CONTENT_LENGTH, answer.body.len());
      answer.body
    }
  };
  builder.body(Body::from(served)).expect("the history response builds")
}
