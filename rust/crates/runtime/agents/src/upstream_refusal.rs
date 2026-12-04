//! The upstream-refusal classification: the error texts that mean the gateway refused a call, so repeating it fails
//! the same way.

/// Error substrings that mark an upstream refusal: the gateway had no deployment to serve the call, or rejected it. An
/// `API Error` line whose status is 401 or 429 marks one too; see [`is_upstream_refusal_error`].
pub const UPSTREAM_REFUSAL_PATTERNS: &[&str] = &["no deployments available", "request rejected"];

/// Return whether an error text is an upstream refusal: the gateway refused the call, so repeating the call fails the
/// same way. The matched classes are the `UPSTREAM_REFUSAL_PATTERNS` substrings and an `API Error` line whose first
/// number is the status 401 or 429. The first number is the status the line states, bare (`API Error: 401 ...`) or in
/// parentheses after a wording (`API Error: Request rejected (429) ...`); a number later on the line, such as a request
/// id, does not count.
pub fn is_upstream_refusal_error(text: &str) -> bool {
  let lowered = text.to_lowercase();
  UPSTREAM_REFUSAL_PATTERNS.iter().any(|pattern| lowered.contains(pattern))
    || lowered.lines().any(|line| matches!(api_error_number(line), Some("401" | "429")))
}

/// The first run of digits after an `API Error` marker on a line, the status the marker states.
fn api_error_number(line: &str) -> Option<&str> {
  let after = line.split_once("api error")?.1;
  after.split(|character: char| !character.is_ascii_digit()).find(|run| !run.is_empty())
}

#[cfg(test)]
mod tests {
  use super::is_upstream_refusal_error;

  #[test]
  fn an_upstream_refusal_names_its_classes_and_a_request_error_is_not_one() {
    // The texts the gateway answered the resume and recovery calls of the 12-03 triage rows with.
    for text in [
      "API Error: Request rejected (429) · No deployments available for selected model, Try again in 5 seconds. \
       Passed model=deepseek-flash. pre-call-checks=True, cooldown_list=[]",
      "API Error: 401 Not allowed to access model due to tags configuration.",
      "API Error: 429 litellm.RateLimitError: RateLimitError: OpenAIException - rate limit exceeded",
    ] {
      assert!(is_upstream_refusal_error(text), "{text}");
    }
    for text in [
      "API Error: 400 Bad Request",
      "API Error: 400 Bad Request (request_id: 0b429c7d-1e2f-4a5b-8c9d-0e1f2a3b4c5d)",
      "API Error: 400 Bad Request (request_id: 429)",
      "write failed: No space left on device",
      "rate limited: 429 from the proxy",
    ] {
      assert!(!is_upstream_refusal_error(text), "{text}");
    }
  }
}
