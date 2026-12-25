//! The errors of a draft operation. The routes map each one to its HTTP status, and the program's automatic send matches
//! on the same values.

use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::responses;
use charliebot_services::draft::DraftSendFailure;
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use serde_json::json;

use crate::log;

#[derive(Debug)]
pub enum DraftError {
  /// The session is not in the store.
  SessionMissing,
  /// The session log holds no `draft_registered` with the draft id.
  NotRegistered(String),
  /// A `draft_sent` for the draft is already logged.
  AlreadySent(String),
  /// A later registered draft names this one in `replaces`.
  Replaced(String),
  /// The draft is withdrawn.
  Withdrawn(String),
  /// The caller may not send this draft.
  NotPermitted(String),
  /// The request names a target, a body or a reply that the platform or the cold-read check refuses.
  Invalid(String),
  /// The platform failed to send. The `draft_failed` event is logged before this error is returned.
  Failed(DraftSendFailure),
  /// The automatic check could not decide. Nothing is posted or logged for the draft.
  Check(anyhow::Error),
  /// The store or a platform failed.
  Internal(String),
}

/// The HTTP response of a draft error.
pub(crate) fn error_response(error: DraftError) -> Response {
  match error {
    DraftError::SessionMissing => {
      responses::http_exception_with_detail(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL)
    }
    DraftError::NotRegistered(detail) => {
      responses::http_exception_with_detail(StatusCode::NOT_FOUND, &detail)
    }
    DraftError::AlreadySent(detail)
    | DraftError::Replaced(detail)
    | DraftError::Withdrawn(detail) => {
      responses::http_exception_with_detail(StatusCode::CONFLICT, &detail)
    }
    DraftError::NotPermitted(detail) => {
      responses::http_exception_with_detail(StatusCode::FORBIDDEN, &detail)
    }
    DraftError::Invalid(detail) => {
      responses::http_exception_with_detail(StatusCode::UNPROCESSABLE_ENTITY, &detail)
    }
    DraftError::Failed(failure) => responses::json(
      StatusCode::BAD_GATEWAY,
      &json!({"detail": failure.detail, (log::OUTCOME): failure.outcome.as_str()}),
    ),
    DraftError::Check(error) => internal(format!("{error:#}")),
    DraftError::Internal(detail) => internal(detail),
  }
}

fn internal(detail: String) -> Response {
  responses::internal_error("RuntimeError", detail)
}
