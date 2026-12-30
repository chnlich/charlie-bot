//! The `Authorization` and caller-session headers on internal-API calls, and the caller session
//! the environment names.

use charliebot_core::credentials;
use charliebot_core::headers::{AUTHORIZATION, bearer_value};
use charliebot_core::run_token::{CALLER_SESSION_HEADER, RUN_TOKEN_ENV, SESSION_ID_ENV};

use crate::exit::{CliExit, charliebot_home_or_exit};

/// The `Authorization` and caller-session headers for one internal-API call.
///
/// A run token in the environment (`CHARLIEBOT_RUN_TOKEN`) always wins and is the only credential
/// sent, so a rejected token surfaces as the server's 401. Without a run token the access key is
/// sent: `credentials.yaml` under `charliebot.access_key`. With neither, no header is sent, because
/// the middleware is a no-op for an empty key.
///
/// When `CHARLIEBOT_SESSION_ID` is non-empty the returned headers also carry
/// `CALLER_SESSION_HEADER` with that value. The access key beside it gets the rights of that
/// session and not the user's, so a command that lost its run token gains no right. Only a command
/// whose environment names no session is the user's.
pub fn internal_api_auth_headers() -> Result<Vec<(String, String)>, CliExit> {
  let token = std::env::var(RUN_TOKEN_ENV)
    .ok()
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty());
  let bearer = match token {
    Some(token) => Some(token),
    None => access_key()?,
  };
  match bearer {
    Some(bearer) => {
      let mut headers = vec![(AUTHORIZATION.to_string(), bearer_value(&bearer))];
      if let Some(session_id) = caller_session() {
        headers.push((CALLER_SESSION_HEADER.to_string(), session_id));
      }
      Ok(headers)
    }
    None => Ok(Vec::new()),
  }
}

/// The session the calling process belongs to: `CHARLIEBOT_SESSION_ID` when it is non-empty.
/// It is the caller-session header's value.
///
/// The value comes from the environment variable only: it names the process the server started,
/// while the cwd only names a directory.
pub fn caller_session() -> Option<String> {
  std::env::var(SESSION_ID_ENV).ok().filter(|value| !value.is_empty())
}

/// The `charliebot.access_key` credential, or `None` when unset. A credentials file that does not
/// load is an error.
fn access_key() -> Result<Option<String>, CliExit> {
  let home = charliebot_home_or_exit()?;
  let credentials =
    credentials::load_credentials(&home).map_err(|error| CliExit::error(error.0))?;
  credentials.access_key().map_err(|error| crate::credentials::unreadable(&error))
}
