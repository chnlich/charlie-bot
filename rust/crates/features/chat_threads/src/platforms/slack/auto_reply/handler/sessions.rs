//! The sessions that the enabled cron tasks bind to the handler, read from the task files as they are now.

use anyhow::{Result, bail};
use charliebot_services::FeatureContext;

use super::policy::HANDLER;

/// The one session the enabled cron tasks bind to the handler. None when no task is enabled.
pub(super) fn bound_session(features: &FeatureContext) -> Result<Option<String>> {
  let sessions = handler_sessions(features)?;
  match sessions.as_slice() {
    [] => Ok(None),
    [session] => Ok(Some(session.clone())),
    _ => bail!("{} sessions are bound to the {HANDLER} handler; it serves one", sessions.len()),
  }
}

/// Whether an enabled cron task binds `session` to the handler.
pub(super) fn is_bound(features: &FeatureContext, session: &str) -> Result<bool> {
  Ok(handler_sessions(features)?.iter().any(|bound| bound == session))
}

fn handler_sessions(features: &FeatureContext) -> Result<Vec<String>> {
  let reader = features.hooks.handler_sessions_reader()?;
  reader(features, HANDLER)
}
