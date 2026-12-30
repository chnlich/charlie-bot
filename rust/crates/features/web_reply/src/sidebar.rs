//! The web reply package's sidebar contribution: three flags of each row. `has_waiting_items` says the session stores a
//! Waiting on you item that no recorded click answered, or holds a login ask (`login_marks`). `keep_improving` is the
//! stored status's improvement mark, and `quota_paced` its quota_paced mark.

use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_services::sidebar::SidebarContribution;
use charliebot_store::Store;
use charliebot_store::layout;
use charliebot_store::metadata::read_session_metadata;
use charliebot_store::sidebar_state::{HAS_WAITING_ITEMS, KEEP_IMPROVING, QUOTA_PACED};

use crate::login_marks;
use crate::status::has_unanswered_waiting;
use crate::status_record::read_stored;

/// The web reply package's sidebar contribution. Its flags read the session's stored status, its click facts and the
/// login asks in memory.
pub(crate) struct WebReplySidebar;

impl SidebarContribution for WebReplySidebar {
  fn watched_files(&self) -> &'static [&'static str] {
    &[METADATA_FILE_NAME]
  }

  fn row_flags(&self, store: &Store, session_id: &str) -> Vec<(&'static str, bool)> {
    let held = login_marks::holds(&store.config().charliebot_home, session_id);
    match stored_flags(store, session_id) {
      Ok((waiting, keep_improving, quota_paced)) => vec![
        (HAS_WAITING_ITEMS, waiting || held),
        (KEEP_IMPROVING, keep_improving),
        (QUOTA_PACED, quota_paced),
      ],
      // A row contribution cannot fail, so the escape is logged and the stored status adds no flag.
      Err(error) => {
        tracing::error!(session_id, error = %error, "web_status_read_failed");
        if held { vec![(HAS_WAITING_ITEMS, true)] } else { Vec::new() }
      }
    }
  }
}

/// What the session's metadata file stores: whether a Waiting on you item stands that no click answered, and the
/// improvement and quota_paced marks. A session without a metadata file stores none.
fn stored_flags(store: &Store, session_id: &str) -> anyhow::Result<(bool, bool, bool)> {
  let path = layout::metadata_path(&store.session_dir(session_id));
  let meta = read_session_metadata(&path)
    .map_err(|error| anyhow::anyhow!("{} is unreadable: {error:?}", path.display()))?;
  let Some(meta) = meta else {
    return Ok((false, false, false));
  };
  let status = read_stored(&meta)?;
  let keep_improving = status.as_ref().is_some_and(|status| status.keep_improving);
  let quota_paced = status.is_some_and(|status| status.quota_paced);
  let waiting = has_unanswered_waiting(store, &meta).unwrap_or_else(|error| {
    tracing::error!(session_id, error = %error, "web_status_read_failed");
    false
  });
  Ok((waiting, keep_improving, quota_paced))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::Home;
  use serde_json::{Value, json};

  #[tokio::test]
  async fn unreadable_click_history_preserves_the_improvement_mark() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let path = layout::metadata_path(&store.session_dir(&sid));
    let mut meta: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    meta["web_status"] = json!({"keep_improving": true, "waiting": [{"text": "Approve"}]});
    std::fs::write(path, meta.to_string()).unwrap();
    assert_eq!(
      WebReplySidebar.row_flags(store, &sid),
      vec![(HAS_WAITING_ITEMS, true), (KEEP_IMPROVING, true), (QUOTA_PACED, false)]
    );
    let log = layout::chat_events_path(&store.session_dir(&sid));
    if log.exists() {
      std::fs::rename(&log, log.with_extension("saved")).unwrap();
    }
    std::fs::create_dir(log).unwrap();
    assert!(store.status_clicked(&sid).is_err());
    assert_eq!(
      WebReplySidebar.row_flags(store, &sid),
      vec![(HAS_WAITING_ITEMS, false), (KEEP_IMPROVING, true), (QUOTA_PACED, false)]
    );
  }

  #[test]
  fn a_corrupt_metadata_file_yields_no_flag_and_a_missing_one_yields_false() {
    let home = Home::new();
    let store = &home.features.store;
    assert_eq!(
      WebReplySidebar.row_flags(store, "missing"),
      vec![(HAS_WAITING_ITEMS, false), (KEEP_IMPROVING, false), (QUOTA_PACED, false)]
    );
    let dir = store.session_dir("corrupt");
    std::fs::create_dir_all(&dir).expect("the session directory exists");
    std::fs::write(layout::metadata_path(&dir), "{not json").expect("the corrupt metadata writes");
    assert!(WebReplySidebar.row_flags(store, "corrupt").is_empty());
  }
}
