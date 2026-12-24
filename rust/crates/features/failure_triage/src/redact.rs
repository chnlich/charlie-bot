//! Removes credentials and long identifiers from a text before it reaches a signature, a row or a model.

use std::sync::LazyLock;

use charliebot_core::credentials::API_KEY_FIELD;
use regex::Regex;

static API_KEY_REDACTION: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)(api_key[=:]\s*)[A-Za-z0-9_\-]{8,}").expect("the API-key expression is valid")
});
static BEARER_REDACTION: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._\-]{8,}").expect("the bearer expression is valid")
});
static SK_REDACTION: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\bsk-[A-Za-z0-9_\-]{8,}").expect("the sk-key expression is valid"));
static TOKEN_REDACTION: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"(?i)(token[=:]\s*)\S{8,}").expect("the token expression is valid"));
static SECRET_HEX: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\b[0-9a-f]{32,}\b").expect("the secret-hex expression is valid"));

/// The text with credentials and long identifiers removed, before it reaches a row or a model.
pub fn redact(text: &str) -> String {
  let mut text = text.to_string();
  let folded = text.to_ascii_lowercase();
  if !text.is_ascii() || folded.contains(API_KEY_FIELD) {
    text = API_KEY_REDACTION.replace_all(&text, "$1<redacted>").into_owned();
  }
  if !text.is_ascii() || folded.contains("bearer") {
    text = BEARER_REDACTION.replace_all(&text, "$1<redacted>").into_owned();
  }
  if text.contains("sk-") {
    text = SK_REDACTION.replace_all(&text, "<redacted>").into_owned();
  }
  if !text.is_ascii() || folded.contains("token") {
    text = TOKEN_REDACTION.replace_all(&text, "$1<redacted>").into_owned();
  }
  if contains_ascii_hex_run(&text, 32) {
    text = SECRET_HEX.replace_all(&text, "<redacted>").into_owned();
  }
  text
}

/// Whether the text holds at least `minimum` ASCII hex digits in a row.
pub(crate) fn contains_ascii_hex_run(text: &str, minimum: usize) -> bool {
  let mut run = 0;
  for byte in text.bytes() {
    if byte.is_ascii_hexdigit() {
      run += 1;
      if run >= minimum {
        return true;
      }
    } else {
      run = 0;
    }
  }
  false
}
