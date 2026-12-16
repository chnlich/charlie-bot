use super::*;

/// The message ids of the Slack arrivals stored in the chat log of `session_id`.
fn slack_arrival_ids(home: &Home, session_id: &str) -> Vec<String> {
  home
    .features
    .store
    .load_chat_events_sync(session_id)
    .unwrap()
    .iter()
    .filter_map(|event| event.to_value()["slack"]["message_id"].as_str().map(str::to_string))
    .collect()
}

#[tokio::test]
async fn a_thread_message_without_an_envelope_team_is_rejected_and_sends_one_owner_dm() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summon_session_id(TEAM, "C_TEST", TS);
  home.thread_session(&session_id, TS).await;
  let event = json!({
    "type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS,
    "ts": "1700000000.000200",
  });

  let result =
    listener_intake::handle_message(&event, None, &home.handles, Arc::clone(&api.client)).await;
  assert_eq!(result.unwrap_err().to_string(), "Slack event envelope has no team_id");
  let dms = home.owner_dms();
  assert_eq!(dms.len(), 1, "{dms:?}");
  for expected in
    ["thread message handler", "C_TEST", TS, "U_ALLOWED", "Slack event envelope has no team_id"]
  {
    assert!(dms[0].contains(expected), "{}", dms[0]);
  }
  assert!(home.launches().is_empty());
}

/// A file reply in a listened thread, sent with no team field on the message. The envelope's top-level `team_id`
/// names the workspace, and the reply lands in the session that listens to its thread.
#[tokio::test]
async fn a_file_reply_without_a_message_team_lands_in_the_thread_session() {
  let home = Home::new();
  let session_id = summon_session_id(TEAM, "C_TEST", TS);
  home.thread_session(&session_id, TS).await;
  let frame = concat!(
    r#"{"type":"events_api","envelope_id":"env-2","payload":{"team_id":"T_TEST","event":"#,
    r#"{"type":"message","subtype":"file_share","user":"U_ALLOWED","channel":"C_TEST","#,
    r#""thread_ts":"1700000000.000100","ts":"1700000000.000200","text":"see the file","files":[{"id":"F_TEST"}]}}}"#,
  );
  let api = FakeApi::start(&[SocketPlan::Deliver(frame)]).await;
  let task = tokio::spawn(run_listener_loop_with_initial_backoff(
    Arc::clone(&home.handles),
    Arc::clone(&api.client),
    ws_client::Settings::default(),
    Duration::ZERO,
  ));
  wait_until(|| slack_arrival_ids(&home, &session_id).contains(&LATER_TS.to_string())).await;

  assert!(home.owner_dms().is_empty());
  task.abort();
  assert!(task.await.unwrap_err().is_cancelled());
}

/// A top-level file post has no listened place when only another thread in the channel has a listener. It ends with no
/// failure DM, with the envelope's `team_id` and without it, so the place check runs before any team failure.
#[tokio::test]
async fn a_file_post_in_a_place_no_session_listens_to_ends_silently() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summon_session_id(TEAM, "C_TEST", TS);
  home.thread_session(&session_id, TS).await;
  let event = json!({
    "type": "message", "subtype": "file_share", "user": "U_ALLOWED", "channel": "C_TEST",
    "ts": LATER_TS, "text": "a file", "files": [{"id": "F_TEST"}],
  });

  for team_id in [Some(TEAM), None] {
    let landed =
      listener_intake::handle_message(&event, team_id, &home.handles, Arc::clone(&api.client))
        .await
        .unwrap();
    assert_eq!(landed, None, "envelope team {team_id:?}");
  }
  assert!(home.owner_dms().is_empty());
  assert!(api.calls().is_empty());
  assert!(slack_arrival_ids(&home, &session_id).is_empty());
}
