//! The policy refusal of a model route. A route that rejects a request under its terms of use and policies answers
//! with a line that opens "Failed to authenticate", so the text reads as a login failure. This module names the
//! refusal by its own text: a turn reports it as its own error, and a run sorts it apart from an authentication failure.

use charliebot_services::backend::MemberFailure;

/// The phrase that a model route's policy refusal carries. Matching ignores case.
const POLICY_REFUSAL_PHRASE: &str = "terms of use and policies";

/// The error a turn reports for a policy refusal. It names the refusal and carries no authentication wording.
pub const POLICY_REFUSAL_REPORT: &str =
  "Policy refusal: the model route rejected this request under its terms of use and policies.";

/// Whether an error text is a model route's policy refusal.
pub fn is_policy_refusal_error(text: &str) -> bool {
  text.to_lowercase().contains(POLICY_REFUSAL_PHRASE)
}

/// The error and the failure that a turn records when its process exits with an error text. A policy refusal reports
/// [`POLICY_REFUSAL_REPORT`] and sorts as [`MemberFailure::PolicyRefused`]. Any other text keeps its error and its
/// failure.
pub fn report_exit_error(
  message: Option<String>,
  failure: Option<MemberFailure>,
) -> (Option<String>, Option<MemberFailure>) {
  match message {
    Some(text) if is_policy_refusal_error(&text) => {
      (Some(POLICY_REFUSAL_REPORT.to_string()), Some(MemberFailure::PolicyRefused))
    }
    message => (message, failure),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_core::event_types::QUOTA_REASON_ACCESS_REFUSED;

  use crate::backend_pool::classify_member_failure;

  /// A manager turn's result text, as the Vertex route's policy refusal carried it (2026-11-12).
  const VERTEX_POLICY_REFUSAL: &str = r#"Failed to authenticate. API Error: 403 litellm.BadRequestError: Vertex_ai_betaException BadRequestError - b'{\n  "error": {\n    "code": 403,\n    "message": "Request rejected in accordance with our terms of use and policies.",\n    "status": "PERMISSION_DENIED"\n  }\n}\n'"#;

  #[test]
  fn a_vertex_policy_refusal_sorts_apart_from_an_authentication_failure() {
    assert_eq!(classify_member_failure(VERTEX_POLICY_REFUSAL, None), MemberFailure::PolicyRefused);
    // The member is recorded out with the access-refusal reason, as before, so the turn does not return to the route.
    assert_eq!(
      MemberFailure::PolicyRefused.availability_reason(),
      Some(QUOTA_REASON_ACCESS_REFUSED)
    );
    let (message, failure) = report_exit_error(Some(VERTEX_POLICY_REFUSAL.to_string()), None);
    assert_eq!(failure, Some(MemberFailure::PolicyRefused));
    let message = message.expect("a policy refusal reports its own error");
    assert!(!message.contains("Failed to authenticate"), "{message}");
  }

  #[test]
  fn a_login_failure_keeps_its_text_and_its_class() {
    let login = "Failed to authenticate. API Error: 401 OAuth token has expired";
    assert_eq!(classify_member_failure(login, None), MemberFailure::AccessRefused);
    assert_eq!(report_exit_error(Some(login.to_string()), None), (Some(login.to_string()), None));
  }
}
