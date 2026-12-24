//! The wait of a session that listens to a pull request: it does not archive itself until the last one leaves it. The
//! wait is silent, as the wait for the user is (`user_finished`): it starts no run and leaves a saved close request
//! valid. An archive by the operator, or by another session, does not wait.

use charliebot_services::FeatureContext;
use charliebot_store::StoreResult;
use charliebot_store::listener_files;

/// Why a session waits to archive itself: it listens to a place whose platform holds the archive (a pull request). None
/// for any other session.
pub fn reason(features: &FeatureContext, session_id: &str) -> StoreResult<Option<String>> {
  let home = &features.store.config().charliebot_home;
  for (name, platform) in features.hooks.listener_platforms() {
    if platform.holds_archive()
      && !listener_files::listeners_of_session(home, name, session_id)?.is_empty()
    {
      return Ok(Some(format!("task {session_id} listens to a pull request")));
    }
  }
  Ok(None)
}
