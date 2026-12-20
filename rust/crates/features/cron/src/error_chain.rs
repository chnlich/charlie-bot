//! The text of a scheduler error that a log line or a session row carries: the whole chain, with every text credential
//! value of the profile replaced, so the text names no secret that the profile holds.

use charliebot_core::credentials::REDACTED;
use charliebot_services::hooks::FeatureContext;

/// The chain of `error` on one line, `outer: inner: root`, with each text credential value replaced by the redaction
/// marker. When the credentials cannot be read their values are unknown, so the chain is withheld and the read error is
/// the text instead.
pub(crate) fn chain_text(features: &FeatureContext, error: &anyhow::Error) -> String {
  match features.credentials.get() {
    Ok(credentials) => credentials
      .text_values()
      .fold(format!("{error:#}"), |text, secret| text.replace(secret, REDACTED)),
    Err(read_error) => {
      format!(
        "the error chain is withheld, since the credentials cannot be read to redact it: {read_error}"
      )
    }
  }
}
