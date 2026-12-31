//! The Claude OAuth credential file of one login, shared by the Claude backend and the host-auth rows. Read only.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use serde_json::Value;
use time::OffsetDateTime;

use crate::home::CREDENTIALS_FILE;
use crate::text_repr::is_truthy;
use crate::utc_datetime::UtcDateTime;

/// The key of the credential file's object that holds the OAuth tokens.
pub const OAUTH_KEY: &str = "claudeAiOauth";
/// The keys of the tokens and of the access token's expiry inside that object.
pub const ACCESS_TOKEN_KEY: &str = "accessToken";
pub const REFRESH_TOKEN_KEY: &str = "refreshToken";
pub const EXPIRES_AT_KEY: &str = "expiresAt";

/// Whether a Claude login has credentials that can serve it: an access token that is valid, or an expired one that
/// a refresh token can still renew.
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
  let oauth = data.get(OAUTH_KEY);
  Ok(oauth.filter(|oauth| oauth.get(ACCESS_TOKEN_KEY).is_some_and(is_truthy)).cloned())
}

/// The access token's expiry in a login's `claudeAiOauth`. The stamp is in milliseconds, as the Claude CLI writes it.
/// An error names the field whose value cannot be used. It never carries credential contents.
pub fn token_expiry(oauth: &Value) -> Result<UtcDateTime, &'static str> {
  let expires_at = oauth.get(EXPIRES_AT_KEY).ok_or("expiresAt_missing")?;
  let expires_at_ms = expires_at.as_i64().ok_or("expiresAt_not_numeric")?;
  let expiry = OffsetDateTime::from_unix_timestamp(expires_at_ms / 1000)
    .map_err(|_| "expiresAt_out_of_range")?;
  Ok(UtcDateTime::from(expiry))
}

/// One login's credential file as read once: its state, and when the login ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaudeLogin {
  pub state: ClaudeCredentialState,
  /// The refresh token's stated expiry, or the access token's when the file holds no refresh token. `None` when the
  /// file states no usable expiry for that token.
  pub ends_at: Option<OffsetDateTime>,
}

/// The login in `config_dir` at `now`. A token with no usable expiry counts as present. An expired
/// access token counts as present while a refresh token that has not expired, or that states no expiry, can still
/// renew it; only a login that cannot renew itself needs the user.
pub fn read_login(config_dir: &Path, now: OffsetDateTime) -> io::Result<ClaudeLogin> {
  let Some(oauth) = read_oauth(config_dir)? else {
    return Ok(ClaudeLogin { state: ClaudeCredentialState::Absent, ends_at: None });
  };
  let access_expiry = token_expiry(&oauth).ok();
  let access_expired = access_expiry.is_some_and(|expiry| expiry.into_inner() <= now);
  let state = if access_expired && !self_renewable(&oauth, now) {
    ClaudeCredentialState::Expired
  } else {
    ClaudeCredentialState::Present
  };
  let ends_at = if has_refresh_token(&oauth) { refresh_expiry(&oauth) } else { access_expiry };
  Ok(ClaudeLogin { state, ends_at: ends_at.map(UtcDateTime::into_inner) })
}

/// Whether the login can mint a new access token itself: it holds a refresh token whose stated expiry has not
/// passed. A refresh token that states no usable expiry counts as renewable; whether the provider still honours it
/// is not something the file can say.
fn self_renewable(oauth: &Value, now: OffsetDateTime) -> bool {
  has_refresh_token(oauth) && refresh_expiry(oauth).is_none_or(|expiry| expiry.into_inner() > now)
}

fn has_refresh_token(oauth: &Value) -> bool {
  oauth.get(REFRESH_TOKEN_KEY).is_some_and(is_truthy)
}

/// The refresh token's expiry in a login's `claudeAiOauth`, in the same milliseconds form as the access token's.
/// `None` when the file states no usable expiry for it.
pub fn refresh_expiry(oauth: &Value) -> Option<UtcDateTime> {
  let expires_at_ms = oauth.get("refreshTokenExpiresAt")?.as_i64()?;
  OffsetDateTime::from_unix_timestamp(expires_at_ms / 1000).ok().map(UtcDateTime::from)
}
