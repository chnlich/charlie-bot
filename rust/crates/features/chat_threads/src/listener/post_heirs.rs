//! Whose post a post is after an elone: a successor takes over its source's posts along with its places.

use charliebot_services::FeatureContext;

use crate::thread_base::ThreadReplyError;

/// The session `poster` and its elone successors, oldest first. A session that was never eloned answers alone.
pub fn heirs(features: &FeatureContext, poster: &str) -> Result<Vec<String>, ThreadReplyError> {
  let chain = features.store.resolve_successor_chain(poster)?;
  if chain.is_empty() {
    return Ok(vec![poster.to_string()]);
  }
  Ok(chain.into_iter().map(|meta| meta.id).collect())
}

/// Whether a post that `poster` made is `session_id`'s own: the session made it, or succeeded its poster by elone.
pub fn is_own(
  features: &FeatureContext,
  poster: &str,
  session_id: &str,
) -> Result<bool, ThreadReplyError> {
  Ok(poster == session_id || heirs(features, poster)?.iter().any(|heir| heir == session_id))
}
