//! The JSON response of a route's body, with the content coding's headers when the body is compressed.

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::Response;
use charliebot_compat::compression::CompressedEncoding;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::ACCEPT_ENCODING;
use http::header::HeaderValue;

pub(super) fn json_bytes_response(body: Bytes, encoding: Option<CompressedEncoding>) -> Response {
  let mut builder = Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, APPLICATION_JSON)
    .header(header::CONTENT_LENGTH, body.len());
  if let Some(coding) = encoding {
    builder = builder
      .header(header::CONTENT_ENCODING, HeaderValue::from_static(coding.content_encoding()))
      .header(header::VARY, HeaderValue::from_static(ACCEPT_ENCODING));
  }
  builder.body(Body::from(body)).expect("a JSON response builds")
}
