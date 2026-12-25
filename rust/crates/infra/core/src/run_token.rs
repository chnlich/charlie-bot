//! What a session's process sends to say who it is: its run's signed token, and its session's id.
//!
//! A token is `<payload>.<signature>`, both unpadded base64url. The payload is the compact, key-sorted
//! JSON of `{"agent", "run_id", "session_id"}`; the signature is HMAC-SHA256 over the payload's base64
//! text, keyed by the operator access key. A token carries no expiry: validity is the signature here
//! and the referenced Run being active, which the caller-identity dependency checks per route.

use std::fmt::{Display, Formatter};

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose};
use base64::{DecodeError, Engine};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};

use crate::event_types::RUN_ID;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::headers::BEARER_PREFIX;
use crate::text_repr;

type HmacSha256 = Hmac<Sha256>;

/// `RUN_TOKEN_ENV`: the environment variable that carries a run's token into its agent process, and the
/// bearer the CLIs present.
pub const RUN_TOKEN_ENV: &str = "CHARLIEBOT_RUN_TOKEN";

/// `SESSION_ID_ENV`: the server writes the session's id into the environment of each process that it
/// starts for that session and that can run a command. The CLIs send it back in
/// `CALLER_SESSION_HEADER`.
pub const SESSION_ID_ENV: &str = "CHARLIEBOT_SESSION_ID";

/// The server's refusal of a run token whose run is unknown or has ended. The CLIs match it to explain the refusal.
pub const RUN_IDENTITY_UNKNOWN_DETAIL: &str = "run token does not reference an active run";

/// `CALLER_SESSION_HEADER`: the header an internal-API call carries its calling session in. With the
/// access key it marks a call from inside a session, which has that session's rights and not the
/// user's. The lowercase spelling, because `HeaderName::from_static` on the server accepts only that
/// form; HTTP header names match case-insensitively.
pub const CALLER_SESSION_HEADER: &str = "x-charliebot-caller-session";

/// The server's refusal of a step that is the user's alone. `step` names the step and opens the
/// sentence, such as "retrying a run". The refused caller is an agent, so the sentence tells it what
/// to do next.
pub fn user_step_refusal(step: &str) -> String {
  format!(
    "{step} is the user's step, so stop and report it; another credential does not change that"
  )
}

/// URL-safe base64 with lenient decoding: missing padding and nonzero trailing bits both decode.
const LENIENT_URL_SAFE: GeneralPurpose = GeneralPurpose::new(
  &base64::alphabet::URL_SAFE,
  GeneralPurposeConfig::new()
    .with_decode_padding_mode(DecodePaddingMode::Indifferent)
    .with_decode_allow_trailing_bits(true),
);

/// The identity one run token binds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunTokenClaims {
  pub session_id: String,
  pub run_id: String,
  pub agent: String,
}

/// Any verification failure; the message is the error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTokenError(pub &'static str);

impl Display for RunTokenError {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.0)
  }
}

impl std::error::Error for RunTokenError {}

/// The unpadded base64url wire form.
pub fn b64url_encode(raw: &[u8]) -> String {
  general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// The decode side of [`b64url_encode`].
///
/// The decoder refuses characters outside the alphabet, so a token padded with junk characters fails
/// instead of being accepted.
pub fn b64url_decode(text: &str) -> Result<Vec<u8>, DecodeError> {
  LENIENT_URL_SAFE.decode(text.trim_end_matches('='))
}

fn signature_of(payload_b64: &str, signing_key: &str) -> Vec<u8> {
  let mut mac =
    HmacSha256::new_from_slice(signing_key.as_bytes()).expect("HMAC takes a key of any length");
  mac.update(payload_b64.as_bytes());
  mac.finalize().into_bytes().to_vec()
}

/// Sign `claims` with the operator access key.
pub fn sign_run_token(claims: &RunTokenClaims, signing_key: &str) -> Result<String, RunTokenError> {
  if signing_key.is_empty() {
    return Err(RunTokenError(
      "cannot sign a run token without a configured charliebot.access_key",
    ));
  }
  let payload =
    json!({"session_id": claims.session_id, (RUN_ID): claims.run_id, "agent": claims.agent});
  let payload_b64 =
    b64url_encode(text_repr::json_dumps(&payload, &text_repr::RUN_TOKEN_PAYLOAD_JSON).as_bytes());
  let signature = signature_of(&payload_b64, signing_key);
  Ok(format!("{payload_b64}.{}", b64url_encode(&signature)))
}

/// Verify the signature and the payload shape; the signature compares in constant time.
pub fn verify_run_token(token: &str, signing_key: &str) -> Result<RunTokenClaims, RunTokenError> {
  if signing_key.is_empty() {
    return Err(RunTokenError("run token presented but no signing key is configured"));
  }
  let (payload_b64, signature_b64) =
    token.split_once('.').ok_or(RunTokenError("malformed run token"))?;
  let expected = signature_of(payload_b64, signing_key);
  let presented =
    b64url_decode(signature_b64).map_err(|_| RunTokenError("malformed run token signature"))?;
  if !bool::from(presented.ct_eq(&expected)) {
    return Err(RunTokenError("run token signature mismatch"));
  }
  let payload_bytes =
    b64url_decode(payload_b64).map_err(|_| RunTokenError("malformed run token payload"))?;
  let payload: Value = serde_json::from_slice(&payload_bytes)
    .map_err(|_| RunTokenError("malformed run token payload"))?;
  let Value::Object(payload) = payload else {
    return Err(RunTokenError("run token payload must be an object"));
  };
  let field = |key: &str| {
    payload.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string)
  };
  match (field("session_id"), field(RUN_ID), field("agent")) {
    (Some(session_id), Some(run_id), Some(agent)) => {
      Ok(RunTokenClaims { session_id, run_id, agent })
    }
    _ => Err(RunTokenError("run token payload must bind session_id, run_id and agent")),
  }
}

/// The bearer credential of an `Authorization` header value, or `""`.
pub fn bearer_from_authorization(header_value: Option<&str>) -> &str {
  match header_value {
    Some(value) => value.strip_prefix(BEARER_PREFIX).unwrap_or(""),
    None => "",
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn claims() -> RunTokenClaims {
    RunTokenClaims {
      session_id: "s-1".to_string(),
      run_id: "r-1".to_string(),
      agent: "worker".to_string(),
    }
  }

  #[test]
  fn a_signed_token_verifies_and_matches_the_wire_form() {
    let token = sign_run_token(&claims(), "k").unwrap();
    assert_eq!(
      token,
      "eyJhZ2VudCI6IndvcmtlciIsInJ1bl9pZCI6InItMSIsInNlc3Npb25faWQiOiJzLTEifQ.oK3czuAVKmjjcdikPLcWwQCe_8bZzTAXJyirCd5LGtg"
    );
    assert_eq!(verify_run_token(&token, "k").unwrap(), claims());
  }

  #[test]
  fn a_bad_signature_is_refused() {
    let token = sign_run_token(&claims(), "k").unwrap();
    assert_eq!(
      verify_run_token(&token, "other-key").unwrap_err().0,
      "run token signature mismatch"
    );
    let (payload, _) = token.split_once('.').unwrap();
    assert_eq!(
      verify_run_token(&format!("{payload}.AAAA"), "k").unwrap_err().0,
      "run token signature mismatch"
    );
    assert_eq!(verify_run_token("no-dot", "k").unwrap_err().0, "malformed run token");
    assert_eq!(
      verify_run_token(&token, "").unwrap_err().0,
      "run token presented but no signing key is configured"
    );
  }

  #[test]
  fn a_validly_signed_payload_must_bind_every_claim() {
    let payload_b64 = b64url_encode(br#"{"session_id":"s","run_id":"","agent":"a"}"#);
    let token = format!("{payload_b64}.{}", b64url_encode(&signature_of(&payload_b64, "k")));
    assert_eq!(
      verify_run_token(&token, "k").unwrap_err().0,
      "run token payload must bind session_id, run_id and agent"
    );
    let payload_b64 = b64url_encode(b"[1]");
    let token = format!("{payload_b64}.{}", b64url_encode(&signature_of(&payload_b64, "k")));
    assert_eq!(verify_run_token(&token, "k").unwrap_err().0, "run token payload must be an object");
  }

  #[test]
  fn bearer_parsing_takes_the_exact_prefix() {
    assert_eq!(bearer_from_authorization(Some("Bearer abc")), "abc");
    assert_eq!(bearer_from_authorization(Some("bearer abc")), "");
    assert_eq!(bearer_from_authorization(None), "");
  }
}
