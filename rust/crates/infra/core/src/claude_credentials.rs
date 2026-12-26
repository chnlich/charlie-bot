//! The Claude OAuth credential file of one login, shared by the Claude backend and the host-auth rows. Read only.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use serde_json::Value;
use time::OffsetDateTime;

use crate::home::CREDENTIALS_FILE;
use crate::text_repr::is_truthy;
use crate::utc_datetime::UtcDateTime;

/// Whether a Claude login has an access token that is usable now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeCredentialState {
  Absent,
  Present,
  Expired,
}

/// The `claudeAiOauth` object of the login in `config_dir`, or `None` when the file or its access token is missing. A
/// file that cannot be read or parsed is an error, so a read failure does not pass for missing credentials.
pub fn read_oauth(config_dir: &Path) -> io::Result<Option<Value>> {
  let path = config_dir.join(CREDENTIALS_FILE);
  let fail = |kind: ErrorKind, problem: String| {
    io::Error::new(kind, format!("Claude credentials at {} {problem}", path.display()))
  };
  let contents = match fs::read_to_string(&path) {
    Ok(contents) => contents,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(fail(error.kind(), format!("could not be read: {error}"))),
  };
  let data = serde_json::from_str::<Value>(&contents)
    .map_err(|error| fail(ErrorKind::InvalidData, format!("are not valid JSON: {error}")))?;
  let oauth = data.get("claudeAiOauth");
  Ok(oauth.filter(|oauth| oauth.get("accessToken").is_some_and(is_truthy)).cloned())
}

/// The access token's expiry in a login's `claudeAiOauth`. The stamp is in milliseconds, as the Claude CLI writes it.
/// An error names the field whose value cannot be used. It never carries credential contents.
pub fn token_expiry(oauth: &Value) -> Result<UtcDateTime, &'static str> {
  let expires_at = oauth.get("expiresAt").ok_or("expiresAt_missing")?;
  let expires_at_ms = expires_at.as_i64().ok_or("expiresAt_not_numeric")?;
  let expiry = OffsetDateTime::from_unix_timestamp(expires_at_ms / 1000)
    .map_err(|_| "expiresAt_out_of_range")?;
  Ok(UtcDateTime::from(expiry))
}

/// The state of the login in `config_dir` at `now`. A token with no usable expiry counts as present.
pub fn read_state(config_dir: &Path, now: OffsetDateTime) -> io::Result<ClaudeCredentialState> {
  Ok(match read_oauth(config_dir)? {
    None => ClaudeCredentialState::Absent,
    Some(oauth) if token_expiry(&oauth).is_ok_and(|expiry| expiry.into_inner() <= now) => {
      ClaudeCredentialState::Expired
    }
    Some(_) => ClaudeCredentialState::Present,
  })
}
