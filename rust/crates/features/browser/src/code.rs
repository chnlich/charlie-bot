//! The connection code's secret. The page joins it to the server's address, and the extension sends the secret back as
//! the first message of its WebSocket.

use charliebot_core::run_token::b64url_encode;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// The text the secret signs. It differs from the login cookie's, so neither value works as the other, and it holds a
/// space, so it is no run token's signature.
const SIGNED_TEXT: &[u8] = b"charliebot browser extension";

/// The secret under the access key `key`.
pub(crate) fn secret(key: &str) -> String {
  sign(key, SIGNED_TEXT)
}

/// The HMAC of `text` under the access key, in base64url.
pub(crate) fn sign(key: &str, text: &[u8]) -> String {
  let mut mac =
    Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC takes a key of any length");
  mac.update(text);
  b64url_encode(&mac.finalize().into_bytes())
}

/// Whether `candidate` is the secret under `key`. A server with no access key admits no extension.
pub(crate) fn admits(candidate: &str, key: Option<&str>) -> bool {
  key.is_some_and(|key| bool::from(candidate.as_bytes().ct_eq(secret(key).as_bytes())))
}

#[cfg(test)]
mod tests {
  use charliebot_core::run_token::{self, RunTokenClaims};

  use super::*;

  /// The secret admits an extension under its own key, and no other credential of that key does.
  #[test]
  fn only_the_secret_admits_an_extension() {
    let claims = RunTokenClaims {
      session_id: "s".to_string(),
      run_id: "r".to_string(),
      agent: "a".to_string(),
    };
    let token = run_token::sign_run_token(&claims, "k-1").expect("the run token signs");
    assert!(admits(&secret("k-1"), Some("k-1")));
    for other in ["k-1", &secret("k-2"), &token, ""] {
      assert!(!admits(other, Some("k-1")), "{other}");
    }
    assert!(!admits(&secret("k-1"), None));
  }
}
