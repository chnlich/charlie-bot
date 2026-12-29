//! Repairs stored listener labels that name a direct message by its channel id (`Slack #D…`). A label is written once,
//! when the listener starts, so only a rewrite shows the person's name for such a listener.

use std::sync::Arc;

use charliebot_session_api::Handles;
use charliebot_store::listener_files;
use charliebot_store::sidebar_state::mark_sidebar_dirty;

use crate::listener::arrival;
use crate::platforms::slack::slack_client::SlackClient;
use crate::platforms::slack::thread_contract::SLACK;
use crate::thread_base::ThreadReplyError;

/// Rewrite every such label whose name reads now. A name that does not read leaves its label as it is.
pub(crate) async fn repair(
  handles: &Arc<Handles>,
  client: &SlackClient,
) -> Result<(), ThreadReplyError> {
  let features = &handles.features;
  let home = arrival::home_of(features)?;
  for (key, file) in listener_files::list_listeners(&home, SLACK.name)? {
    let Some(channel) = key.split('-').nth(1).filter(|channel| channel.starts_with('D')) else {
      continue;
    };
    let raw = format!("#{channel}");
    if !file.label.contains(&raw) {
      continue;
    }
    let name = client.conversation_label(channel).await;
    if name == raw {
      continue;
    }
    let guard = features.store.control_lock().await;
    // Read again under the lock: the place may have moved or gone during the Slack read.
    if let Some(mut file) = listener_files::read_listener(&home, SLACK.name, &key)? {
      file.label = file.label.replace(&raw, &name);
      listener_files::write_listener(&home, SLACK.name, &key, &file, &guard)?;
      mark_sidebar_dirty(&file.session_id);
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::platforms::slack::test_support::{FakeApi, Home};

  #[tokio::test]
  async fn a_stored_label_with_a_direct_message_id_is_rewritten() {
    let fake = FakeApi::start(&[]).await;
    fake.set_user_display_name("U_PEER", "Dana Park");
    let home = Home::with_api(&fake);
    let key = "T_TEST-D0SYNTHETIC-1700000000.000100";
    let label = "Slack #D0SYNTHETIC thread 1700000000.000100";
    home.listen(&SLACK, key, "s-dm", label, Default::default()).await;

    repair(&home.handles, &fake.client).await.unwrap();

    assert_eq!(
      home.listener(&SLACK, key).unwrap().label,
      "Slack DM with Dana Park thread 1700000000.000100"
    );
  }
}
