//! The asker's name that rows and drafts show.

use anyhow::{Result, bail};
use serde_json::Value;

use super::context::Run;

/// The display name of a Slack user, which the rows and the drafts show.
pub(super) async fn asker_name(run: &Run<'_>, user: &str) -> Result<String> {
  display_name(user, &run.authors.required(run.pipeline.slack(), user).await?)
}

/// The display name a `users.info` user object gives `user`, for a caller that already read the object.
pub(super) fn display_name(user: &str, profile: &Value) -> Result<String> {
  for field in ["/profile/display_name", "/profile/real_name", "/real_name"] {
    if let Some(name) =
      profile.pointer(field).and_then(Value::as_str).filter(|name| !name.is_empty())
    {
      return Ok(name.to_string());
    }
  }
  bail!("Slack user {user} has no display name")
}
