//! The shape an operator's send request must have. A form and a link ping on an artifact page can carry the operator's
//! cookie but cannot declare a JSON body, so neither sends.

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_compat::responses;
use charliebot_services::caller_identity::CallerIdentity;

/// The refusal of an operator's send that does not declare `application/json`.
pub(crate) fn refusal(headers: &HeaderMap, caller: &CallerIdentity) -> Option<Response> {
  let json = headers
    .get(header::CONTENT_TYPE)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.split(';').next())
    .is_some_and(|media| media.trim().eq_ignore_ascii_case(APPLICATION_JSON));
  (caller.is_operator() && !json).then(|| {
    responses::http_exception_with_detail(
      StatusCode::UNSUPPORTED_MEDIA_TYPE,
      format!("an operator's send declares the content type {APPLICATION_JSON}").as_str(),
    )
  })
}
