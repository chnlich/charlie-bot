//! The session's own posts on a platform whose posts carry no session mark of their own (Discord, Feishu). A reply records
//! the key of each post it makes under the posting session, and a listened place skips a message whose key names the
//! session that listens to it. The record itself lives in the store (`listener_posts`); this module is the one place
//! that writes it and reads it on the listener's side.

use anyhow::Context;
use charliebot_services::FeatureContext;
use charliebot_store::listener_posts;
use serde_json::Value;

use crate::listener::arrival::home_of;
use crate::thread_base::{ThreadPlatform, ThreadReplyError};

/// Record that `session_id` posted the message or nonce `key`. The record must be written before the platform can
/// echo the post, which is why a nonce is recorded before its post is sent.
pub async fn record_post(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  key: &str,
  session_id: &str,
) -> Result<(), ThreadReplyError> {
  let home = home_of(features)?;
  let _ = listener_posts::posted_by(&home, platform.name, key);
  listener_posts::record_post(&home, platform.name, key, session_id)?;
  Ok(())
}

/// Record the message `created`, as the platform answered its post with the id under `id_field`, as a post of
/// `session_id`, and return its id.
pub(crate) async fn record_created(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  created: &Value,
  id_field: &str,
  session_id: &str,
) -> anyhow::Result<String> {
  let name = platform.display_name;
  let id = created[id_field]
    .as_str()
    .with_context(|| format!("the created {name} message names no {id_field}"))?;
  record_post(features, platform, id, session_id).await?;
  Ok(id.to_string())
}

/// The session that posted the message or nonce `key`, or None when no post record names it.
pub fn posted_session(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  key: &str,
) -> Result<Option<String>, ThreadReplyError> {
  Ok(listener_posts::posted_by(&home_of(features)?, platform.name, key)?)
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;
  use std::sync::Arc;
  use std::time::Duration;

  use charliebot_services::{FeatureContext, RuntimeHooks, test_home};
  use charliebot_store::listener_posts;
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};
  use serde_json::{Map, Value, json};
  use tempfile::TempDir;

  use super::*;
  use crate::platforms::discord::thread_contract::DISCORD;

  /// A feature context over a synthetic home.
  fn scratch_features() -> (TempDir, Arc<FeatureContext>) {
    let home = tempfile::tempdir().expect("a scratch home");
    std::fs::write(
      home.path().join("config.yaml"),
      test_home::config_with_workspace(home.path(), ""),
    )
    .expect("the synthetic config writes");
    let features = test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
    (home, features)
  }

  /// The post record finishes while another task holds the control lock.
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn the_post_record_writes_while_the_control_lock_is_held() {
    let (_home, features) = scratch_features();
    let guard = features.store.control_lock().await;
    let write = tokio::spawn({
      let features = Arc::clone(&features);
      async move { record_post(&features, &DISCORD, "nonce-lock", "s-poster").await }
    });
    tokio::time::timeout(Duration::from_secs(30), write)
      .await
      .expect("the post record finishes while the control lock is held")
      .expect("the write task joins")
      .expect("the post record writes");
    drop(guard);
    let home = home_of(&features).expect("the home resolves");
    assert_eq!(
      listener_posts::posted_by(&home, DISCORD.name, "nonce-lock")
        .expect("the post record reads")
        .as_deref(),
      Some("s-poster")
    );
  }

  /// Post records and locked appends at the same moment each land once, and the chat log stays whole.
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn post_records_and_locked_appends_each_land_once() {
    let (_home, features) = scratch_features();
    let session_id = features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic-post-records".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Synthetic post records".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("the session is created")
      .id;
    let home = home_of(&features).expect("the home resolves");
    let guard = features.store.control_lock().await;
    let mut writes = Vec::new();
    for index in 0..4 {
      writes.push(tokio::spawn({
        let features = Arc::clone(&features);
        let key = format!("nonce-{index}");
        let session = format!("s-poster-{index}");
        async move { record_post(&features, &DISCORD, &key, &session).await }
      }));
    }
    for index in 0..4 {
      features
        .store
        .append_chat_event_locked(
          &guard,
          &session_id,
          json!({"type": "user", "content": format!("locked-{index}")}),
        )
        .expect("the locked append writes");
    }
    for write in writes {
      tokio::time::timeout(Duration::from_secs(30), write)
        .await
        .expect("the post records finish while the control lock is held")
        .expect("the write task joins")
        .expect("the post record writes");
    }
    guard.release().await.expect("the control lock's durability wait completes");
    for index in 0..4 {
      let key = format!("nonce-{index}");
      assert_eq!(
        listener_posts::posted_by(&home, DISCORD.name, &key)
          .expect("the post record reads")
          .as_deref(),
        Some(format!("s-poster-{index}").as_str()),
        "post record {key} names its session"
      );
    }
    let path = features.store.chat_events_path(&session_id);
    let text = std::fs::read_to_string(&path).expect("the chat log reads");
    let mut ids = HashSet::new();
    let mut locked = 0;
    for line in text.lines() {
      let event: Value = serde_json::from_str(line).expect("every log line is whole JSON");
      let id = event["id"].as_str().expect("a log event names its id").to_string();
      assert!(ids.insert(id.clone()), "event {id} appears twice");
      if event["content"].as_str().is_some_and(|text| text.starts_with("locked-")) {
        locked += 1;
      }
    }
    assert_eq!(locked, 4, "each locked append landed once");
  }
}
