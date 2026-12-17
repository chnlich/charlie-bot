//! The Claude CLI's own reason for a failed renewal, as the server log's usage warning records it.
//!
//! The CLI prints its failure reason as its last output line. That output can also carry the login's identity, so the
//! reason keeps that one line, with e-mail addresses and token-like words replaced, and at most `REASON_LIMIT`
//! characters.

use std::sync::LazyLock;

use regex::Regex;

/// The longest reason the server log records, in characters.
const REASON_LIMIT: usize = 200;

static EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")
    .expect("a constant pattern compiles")
});

static TOKEN_LIKE_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"[A-Za-z0-9_.-]{32,}").expect("a constant pattern compiles"));

/// The last non-empty line of `output`, redacted. `None` when `output` has no such line.
pub fn reason_from(output: &str) -> Option<String> {
  let line = output.lines().rev().find(|line| !line.trim().is_empty())?.trim();
  let without_emails = EMAIL_RE.replace_all(line, "<email>");
  let redacted = TOKEN_LIKE_RE.replace_all(&without_emails, "<token>");
  Some(redacted.chars().take(REASON_LIMIT).collect())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_reason_is_the_last_non_empty_line() {
    let output = "Starting session\nFailed to authenticate: OAuth session expired\n\n";
    assert_eq!(
      reason_from(output).as_deref(),
      Some("Failed to authenticate: OAuth session expired")
    );
  }

  #[test]
  fn an_empty_output_has_no_reason() {
    assert_eq!(reason_from("\n  \n"), None);
  }

  #[test]
  fn an_e_mail_address_and_a_token_like_word_are_replaced() {
    let output =
      "Signed in as chao@example.com with sk-ant-oat01-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    assert_eq!(reason_from(output).as_deref(), Some("Signed in as <email> with <token>"));
  }

  #[test]
  fn a_long_line_is_cut_to_the_limit() {
    let output = format!("{}\n", "word ".repeat(100));
    assert_eq!(reason_from(&output).map(|reason| reason.chars().count()), Some(REASON_LIMIT));
  }
}
