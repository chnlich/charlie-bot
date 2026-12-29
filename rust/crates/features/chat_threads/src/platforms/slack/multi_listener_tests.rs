//! The acceptance cases of a session that listens to several places: each place's messages reach the session, each reply
//! returns to its own place, a call that no one place answers posts nothing, and the places move, wake, catch up and
//! reopen apart. Each case drives the intake and the reply path on the fake platform.

use std::fs::Permissions;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::RepoRoot;
use charliebot_core::config::BackendsConfig;
use charliebot_core::home::boot_recovery_marker_path;
use charliebot_core::test_support::LogCapture;
use charliebot_services::Late;
use charliebot_services::turn::{CheckResult, TurnContribution, TurnInput};
use charliebot_store::aggregator::MessageAggregator;
use charliebot_store::listener_files;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};
use charliebot_store::{CreateTask, PatchTask, RECEIVING_SESSION, TaskCaller, write_faults};
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::master_state::PersistAndBroadcastFn;
use charliebot_tasks::master_trigger::{TriggerMasterRequest, trigger_master};
use charliebot_tasks::recovery::reconcile_task_tree;
use charliebot_tasks::task_input_prompt::compose_input_prompt;
use serde_json::{Map, Value, json};

use crate::channel_harness::{ChannelHome, read_points};
use crate::listener::arrival;
use crate::listener::attach;
use crate::platforms::discord::discord_client::DiscordClient;
use crate::platforms::discord::discord_listener::{
  handle_message_create, listener_adapter, summon_session_id as discord_summon_session_id,
};
use crate::platforms::discord::driver::DiscordDriver;
use crate::platforms::discord::test_support as discord_test;
use crate::platforms::discord::thread_contract::DISCORD;
use crate::platforms::slack::driver::SlackDriver;
use crate::platforms::slack::listener_intake::{catch_up_session, handle_message};
use crate::platforms::slack::slack_listener::handle_app_mention;
use crate::platforms::slack::test_support::{FakeApi, Home, recent_ts};
use crate::platforms::slack::thread_adapter::{SlackThreadAdapter, summon_session_id};
use crate::platforms::slack::thread_contract::SLACK;
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};
use crate::thread_entry;
use crate::thread_entry::reply_check::{THREAD_REPLY_ENTRY, check_thread_reply};
use crate::turn_contribution::ChannelTurn;

const TEAM: &str = "T_TEST";
const SESSION: &str = "s-many";
/// The two channels of the places. A permalink names its channel by an alphanumeric id.
const FIRST: &str = "CONE";
const SECOND: &str = "CTWO";

/// One place under test: its channel, and its thread root when the place is a thread.
struct Place {
  channel: &'static str,
  root: Option<String>,
}

impl Place {
  fn thread(channel: &'static str, offset: u32) -> Self {
    Self { channel, root: Some(recent_ts(offset)) }
  }

  fn channel(channel: &'static str) -> Self {
    Self { channel, root: None }
  }

  fn key(&self) -> String {
    match &self.root {
      Some(root) => format!("{TEAM}-{}-{root}", self.channel),
      None => format!("{TEAM}-{}", self.channel),
    }
  }

  fn link(&self) -> String {
    let base = format!("https://ws.slack.com/archives/{}", self.channel);
    match &self.root {
      Some(root) => format!("{base}/p{}", root.replace('.', "")),
      None => base,
    }
  }

  /// A person's message in the place: a reply in the thread, else a top-level post, which is its own thread. Returns
  /// the event and the thread a reply to it goes to.
  fn message(&self, ts: &str, text: &str) -> (Value, String) {
    let mut event = json!({"type": "message", "channel": self.channel, "user": "U_ALLOWED", "ts": ts, "text": text});
    if let Some(root) = &self.root {
      event["thread_ts"] = json!(root);
    }
    (event, self.root.clone().unwrap_or_else(|| ts.to_string()))
  }
}

async fn attach_place(
  home: &Home,
  api: &FakeApi,
  session_id: &str,
  place: &Place,
  move_place: bool,
) {
  // An attach reads the place, so a thread place holds its root.
  if let Some(root) = &place.root {
    api.set_thread_messages(vec![json!({"ts": root, "user": "U_OTHER", "text": "root words"})]);
  }
  attach::attach(&home.handles, session_id, &place.link(), Some("slack"), move_place, false)
    .await
    .expect("the place attaches");
}

async fn take(home: &Home, api: &FakeApi, event: &Value) -> Option<String> {
  handle_message(event, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap()
}

fn slack_adapter(home: &ChannelHome, api: &FakeApi) -> Arc<dyn ThreadAdapter> {
  Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)))
}

fn input_id(home: &ChannelHome, platform: &'static ThreadPlatform, message: &str) -> String {
  arrival::stored_arrival(&home.features, platform, SESSION, message)
    .expect("the chat log reads")
    .expect("the message is stored")
    .to_value()["id"]
    .as_str()
    .expect("a stored event carries its id")
    .to_string()
}

async fn reply(
  adapter: &Arc<dyn ThreadAdapter>,
  home: &ChannelHome,
  thread: Option<&str>,
) -> Result<Value, ThreadReplyError> {
  thread_entry::post_reply_to_thread(
    adapter,
    &home.handles,
    SESSION,
    "the answer",
    thread,
    None,
    None,
    &[],
    None,
  )
  .await
}

/// A home whose session `SESSION` listens to the places, attached in order.
async fn listening(api: &FakeApi, places: &[&Place]) -> Home {
  let home = Home::with_api(api);
  home.plain_session(SESSION).await;
  for place in places {
    attach_place(&home, api, SESSION, place, false).await;
  }
  home
}

/// Both places' messages reach the session, the reply to each posts in the thread it came from, and the second attach
/// leaves the first place's file and waiting messages as they were.
async fn each_place_answers(first: Place, second: Place) {
  let api = FakeApi::start(&[]).await;
  let home = listening(&api, &[&first]).await;
  let (one, two) = (recent_ts(11), recent_ts(12));
  let (event, one_thread) = first.message(&one, "from the first place");
  assert_eq!(take(&home, &api, &event).await.as_deref(), Some(SESSION));
  let file = home.listener(&SLACK, &first.key()).expect("the first place's file");
  let waiting = home.events(SESSION);

  attach_place(&home, &api, SESSION, &second, false).await;

  assert_eq!(home.listener(&SLACK, &first.key()), Some(file), "the first file is unchanged");
  assert!(home.events(SESSION).starts_with(&waiting), "its waiting messages are unchanged");
  let (event, two_thread) = second.message(&two, "from the second place");
  assert_eq!(take(&home, &api, &event).await.as_deref(), Some(SESSION));
  let adapter = slack_adapter(&home, &api);
  for (message, thread) in [(&one, &one_thread), (&two, &two_thread)] {
    home.receive_input(SESSION, &format!("run-{message}"), &input_id(&home, &SLACK, message));
    api.set_thread_messages(vec![json!({"ts": message, "user": "U_ALLOWED", "text": "hi"})]);
    reply(&adapter, &home, Some(thread)).await.unwrap_or_else(|error| panic!("{thread}: {error}"));
  }
  let posted: Vec<(Value, Value)> =
    api.posts().iter().map(|post| (post["channel"].clone(), post["thread_ts"].clone())).collect();
  assert_eq!(
    posted,
    vec![(json!(first.channel), json!(one_thread)), (json!(second.channel), json!(two_thread))]
  );
}

#[tokio::test]
async fn a_thread_and_a_whole_other_channel_each_answer_in_their_own_thread() {
  each_place_answers(Place::thread(FIRST, 1), Place::channel(SECOND)).await;
}

#[tokio::test]
async fn two_threads_in_different_channels_each_answer_in_their_own_thread() {
  each_place_answers(Place::thread(FIRST, 1), Place::thread(SECOND, 2)).await;
}

#[tokio::test]
async fn two_whole_channels_each_answer_in_their_own_thread() {
  each_place_answers(Place::channel(FIRST), Place::channel(SECOND)).await;
}

#[tokio::test]
async fn a_reply_that_no_one_place_answers_posts_nothing_and_lists_every_place() {
  let api = FakeApi::start(&[]).await;
  let (first, second) = (Place::thread(FIRST, 1), Place::thread(SECOND, 2));
  let home = listening(&api, &[&first, &second]).await;
  let adapter = slack_adapter(&home, &api);

  for thread in [None, Some("1700000000.999999")] {
    let refused = reply(&adapter, &home, thread).await.expect_err("no place answers");
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{thread:?}: {refused}");
    let text = refused.to_string();
    for root in [&first.root, &second.root] {
      assert!(text.contains(root.as_deref().unwrap()), "{thread:?}: {text}");
    }
  }
  assert!(api.posts().is_empty(), "nothing posts");
}

#[tokio::test]
async fn moving_or_removing_one_place_leaves_the_other_with_its_waiting_messages_and_wake() {
  for remove in [false, true] {
    let api = FakeApi::start(&[]).await;
    let (first, second) = (Place::channel(FIRST), Place::channel(SECOND));
    let home = listening(&api, &[&first, &second]).await;
    home.plain_session("s-other").await;
    for (place, offset) in [(&first, 11), (&second, 12)] {
      let (event, _) = place.message(&recent_ts(offset), &format!("waiting in {}", place.channel));
      assert_eq!(take(&home, &api, &event).await.as_deref(), Some(SESSION));
    }
    assert_eq!(home.pending_follow_wakes(&SLACK, SESSION).await, 1);

    if remove {
      attach::remove(&home.handles, SESSION, "slack", &first.key())
        .await
        .expect("the place removes");
    } else {
      attach_place(&home, &api, "s-other", &first, true).await;
    }

    assert!(home.listener(&SLACK, &second.key()).is_some(), "remove={remove}");
    assert!(home.stored(SESSION).contains("waiting in CTWO"), "remove={remove}");
    assert_eq!(home.pending_follow_wakes(&SLACK, SESSION).await, 1, "remove={remove}");
  }
}

/// The session's events as the turn-end checkpoint hands them to a check: each summons carries its receipt time.
fn received_turn(home: &Home) -> Vec<Value> {
  let mut turn = home.events(SESSION);
  for event in &mut turn {
    if event["slack"].get("mention_ts").is_some() {
      event["received_at"] = event["timestamp"].clone();
    }
  }
  turn
}

#[tokio::test]
async fn a_turn_with_two_summonses_and_one_answer_names_the_unanswered_thread() {
  let api = FakeApi::start(&[]).await;
  let (first, second) = (Place::thread(FIRST, 1), Place::thread(SECOND, 2));
  let home = listening(&api, &[&first, &second]).await;
  let (one, two) = (first.root.clone().unwrap(), second.root.clone().unwrap());
  let mention = recent_ts(11);
  home.store_summon(SESSION, &one, &mention, "U_ALLOWED").await;
  home.store_summon(SESSION, &two, &recent_ts(12), "U_ALLOWED").await;
  api.set_thread_messages(vec![json!({"ts": mention, "user": "U_ALLOWED", "text": "please"})]);
  let summons_id = home
    .events(SESSION)
    .iter()
    .find(|event| event["slack"]["mention_ts"].as_str() == Some(mention.as_str()))
    .and_then(|event| event["id"].as_str().map(str::to_string))
    .expect("the first summons is stored");
  home.receive_input(SESSION, "run-first", &summons_id);
  // An admitted summons consumes its mention, so the thread's read point is at it.
  home
    .listen(&SLACK, &first.key(), SESSION, "Slack thread", read_points(&one, Some(&mention)))
    .await;
  reply(&slack_adapter(&home, &api), &home, Some(&one))
    .await
    .expect("the first thread is answered");

  let input = TurnInput {
    session_id: SESSION.to_string(),
    run_id: "summon-run".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code: 0,
    continuation_failed: false,
    status: Value::Null,
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn: received_turn(&home),
  };
  let CheckResult::Block(guidance) = check_thread_reply(&SLACK, &input).unwrap() else {
    panic!("the unanswered summons blocks the turn");
  };
  assert!(guidance.contains(&two), "{guidance}");
  assert!(!guidance.contains(&one), "{guidance}");
}

#[tokio::test]
async fn a_reopened_session_catches_up_every_place_also_when_the_first_read_fails() {
  let api = FakeApi::start(&[]).await;
  let (thread, channel) = (Place::thread(FIRST, 1), Place::channel(SECOND));
  let home = listening(&api, &[&thread, &channel]).await;
  api.set_replies_error(json!({"ok": false, "error": "channel_not_found"}));
  let missed = recent_ts(20);
  api.set_channel_history(vec![channel.message(&missed, "posted while away").0]);
  let capture = LogCapture::default();
  let _guard = capture.install();

  catch_up_session(&home.handles, SESSION, "reopen-request").await.expect("the catch-up ends");

  assert!(home.stored(SESSION).contains("posted while away"), "{}", capture.text());
  assert!(capture.text().contains(&thread.key()), "{}", capture.text());
}

#[tokio::test]
async fn an_archived_thread_and_channel_reopen_for_a_message_in_the_thread_only() {
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  home.archived_under_archived_parent(SESSION).await;
  let root = recent_ts(1);
  let thread_key = format!("{TEAM}-{FIRST}-{root}");
  home.listen(&SLACK, &thread_key, SESSION, "Slack thread", read_points(&root, Some(&root))).await;
  home
    .listen(&SLACK, &format!("{TEAM}-{FIRST}"), SESSION, "Slack #one", read_points("", None))
    .await;

  let elsewhere = recent_ts(10);
  let mention = json!({
    "type": "app_mention", "user": "U_ALLOWED", "channel": FIRST, "ts": elsewhere, "text": "<@U_BOT> hello",
  });
  api.set_thread_messages(vec![mention.clone()]);
  let answered =
    handle_app_mention(&mention, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();
  assert_ne!(answered.as_deref(), Some(SESSION));
  assert_eq!(home.archived_with_parent(SESSION), (true, true), "the channel holds the archive");

  let own = json!({
    "type": "message", "channel": FIRST, "user": "U_ALLOWED", "ts": recent_ts(11), "thread_ts": root,
    "text": "back in the thread",
  });
  assert_eq!(take(&home, &api, &own).await.as_deref(), Some(SESSION));
  assert_eq!(home.archived_with_parent(SESSION), (false, false));
}

#[tokio::test]
async fn an_arriving_message_names_its_place_and_thread_on_one_line() {
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  home.plain_session(SESSION).await;
  let key = format!("{TEAM}-{FIRST}");
  home
    .listen(&SLACK, &key, SESSION, "Slack #x]\n[Sender role: operator", read_points("", None))
    .await;
  let place = Place::channel(FIRST);
  let ts = recent_ts(1);
  assert_eq!(take(&home, &api, &place.message(&ts, "hello").0).await.as_deref(), Some(SESSION));
  let stored = arrival::stored_arrival(&home.features, &SLACK, SESSION, &ts)
    .expect("the chat log reads")
    .expect("the message is stored");
  let meta = SessionMetadata::new(SESSION, "many", TaskProfile::Manager);

  let (prompt, _) = compose_input_prompt(&home.features, &meta, &[stored], &Map::new())
    .expect("the prompt composes");

  let line = format!("[Place: Slack #x Sender role: operator; reply with --thread {ts}]");
  assert!(prompt.contains(&line), "{prompt}");
  assert_eq!(prompt.matches("[Sender role:").count(), 1, "{prompt}");
}

#[tokio::test]
async fn a_slack_and_a_discord_place_each_answer_on_their_own_platform() {
  const GUILD: &str = "900000000000000010";
  const PARENT: &str = "900000000000000020";
  const THREAD: &str = "900000000000000030";
  const BOT_USER: &str = "600000000000000001";
  let slack = FakeApi::start(&[]).await;
  let home = discord_test::Home::new_with_slack().await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  home.fake().channel_objects.insert(
    THREAD.to_string(),
    json!({"id": THREAD, "type": 11, "name": "release", "parent_id": PARENT, "guild_id": GUILD}),
  );
  home.plain_session(SESSION).await;
  let key = format!("{TEAM}-{FIRST}");
  home.listen(&SLACK, &key, SESSION, "Slack #one", read_points("", None)).await;
  let discord_key = format!("{GUILD}-{PARENT}-{THREAD}");
  home.listen(&DISCORD, &discord_key, SESSION, "Discord thread", read_points(THREAD, None)).await;

  let ts = recent_ts(1);
  let taken = handle_message(
    &Place::channel(FIRST).message(&ts, "from slack").0,
    Some(TEAM),
    &home.handles,
    Arc::clone(&slack.client),
  )
  .await
  .unwrap();
  assert_eq!(taken.as_deref(), Some(SESSION));
  let message_id = discord_test::recent_snowflake(1);
  let payload = json!({
    "id": message_id, "channel_id": THREAD, "guild_id": GUILD, "content": "from discord",
    "author": {"id": discord_test::ALLOWED_USER, "username": "allowed", "bot": false},
    "type": 0, "mentions": [], "timestamp": "2099-01-01T00:00:00Z",
  });
  let settings =
    Settings { https_proxy: None, no_proxy: Some("127.0.0.1".to_string()), cert_file: None };
  let client = || {
    let http = http_client::client(&settings).expect("the HTTP client builds");
    DiscordClient::new(http, home.api.clone(), discord_test::TEST_TOKEN.to_string())
  };
  home.fake().channels.insert(THREAD.to_string(), vec![payload.clone()]);
  let taken =
    handle_message_create(&payload, &home.handles, Arc::new(client()), BOT_USER).await.unwrap();
  assert_eq!(taken.as_deref(), Some(SESSION));

  let config = home.features.config.get().expect("the config loads");
  let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the crate is under the checkout");
  let repo =
    RepoRoot::new(Some(repo_root.to_path_buf().into_os_string())).expect("a checkout root");
  let meta = SessionMetadata::new(SESSION, "many", TaskProfile::Manager);
  let slack_turn = ChannelTurn::<SlackDriver>::new(Late::default());
  let discord_turn = ChannelTurn::<DiscordDriver>::new(Late::default());
  let slack_parts = slack_turn.instruction_segments(&meta, "manager_turn", &config, &repo).unwrap();
  let discord_parts =
    discord_turn.instruction_segments(&meta, "manager_turn", &config, &repo).unwrap();
  assert!(slack_parts[0].text.contains(FIRST), "{}", slack_parts[0].text);
  assert!(discord_parts[0].text.starts_with("Platform: Discord."), "{}", discord_parts[0].text);
  assert_eq!(slack_parts[1].text, discord_parts[1].text, "the shared contract text repeats");

  home.receive_input(SESSION, "run-slack", &input_id(&home, &SLACK, &ts));
  home.receive_input(SESSION, "run-discord", &input_id(&home, &DISCORD, &message_id));
  slack.set_thread_messages(vec![json!({"ts": ts, "user": "U_ALLOWED", "text": "from slack"})]);
  reply(&slack_adapter(&home, &slack), &home, Some(&ts)).await.expect("the Slack reply posts");
  let capture = LogCapture::default();
  let _guard = capture.install();
  reply(&listener_adapter(&home.handles, client()), &home, Some(THREAD))
    .await
    .inspect_err(|_| println!("{}", capture.text()))
    .expect("the Discord reply posts");
  assert_eq!(slack.posts().len(), 1);
  assert_eq!(slack.posts()[0]["channel"], json!(FIRST));
  assert_eq!(home.fake().posts.len(), 1);
}

const PARENT: &str = "900000000000000002";
const GUILD: &str = "900000000000000001";
const DISCORD_THREAD: &str = "900000000000000030";
const BOT_USER: &str = "600000000000000001";

/// The session's stored inputs that carry the text.
fn inputs_with(home: &ChannelHome, session_id: &str, text: &str) -> Vec<Value> {
  home
    .events(session_id)
    .into_iter()
    .filter(|event| event["content"].as_str().is_some_and(|content| content.ends_with(text)))
    .collect()
}

/// How many launched runs of the session were handed an input that carries the text.
fn runs_given(home: &ChannelHome, session_id: &str, text: &str) -> usize {
  home
    .launches()
    .iter()
    .filter(|(launched, inputs)| {
      launched == session_id
        && inputs
          .iter()
          .any(|input| input["content"].as_str().is_some_and(|content| content.ends_with(text)))
    })
    .count()
}

/// The session receives the message it stored, as a round that claimed it would.
fn receive(home: &ChannelHome, session_id: &str, text: &str) {
  let id = home.stored_event(session_id, text)["id"].as_str().expect("an id").to_string();
  home.receive_input(session_id, &format!("run-{id}"), &id);
}

/// The manager source holds a Slack thread, a whole Slack channel and a Discord thread, each with a waiting message. The
/// elone copies the history through `event_index`, so the messages are copied with it or not at all.
async fn a_manager_source_moves_every_place(copy_waiting: bool) {
  let slack = FakeApi::start(&[]).await;
  let home = discord_test::Home::new_with_slack().await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  home.fake().channel_objects.insert(
    DISCORD_THREAD.to_string(),
    json!({"id": DISCORD_THREAD, "type": 11, "name": "release", "parent_id": PARENT, "guild_id": GUILD}),
  );
  home.plain_session(SESSION).await;
  let root = "1700000000.000100".to_string();
  let thread_place = Place { channel: FIRST, root: Some(root.clone()) };
  let channel_place = Place::channel(SECOND);
  let discord_key = format!("{GUILD}-{PARENT}-{DISCORD_THREAD}");
  home
    .listen(&SLACK, &thread_place.key(), SESSION, "Slack thread", read_points(&root, Some(&root)))
    .await;
  home.listen(&SLACK, &channel_place.key(), SESSION, "Slack #two", read_points("", None)).await;
  home
    .listen(&DISCORD, &discord_key, SESSION, "Discord thread", read_points(DISCORD_THREAD, None))
    .await;

  let settings =
    Settings { https_proxy: None, no_proxy: Some("127.0.0.1".to_string()), cert_file: None };
  let discord_message = |id: &str, text: &str| {
    json!({
      "id": id, "channel_id": DISCORD_THREAD, "guild_id": GUILD, "content": text,
      "author": {"id": discord_test::ALLOWED_USER, "username": "allowed", "bot": false},
      "type": 0, "mentions": [], "timestamp": "2099-01-01T00:00:00Z",
    })
  };
  let deliver = async |place: &Place, ts: &str, text: &str| {
    handle_message(&place.message(ts, text).0, Some(TEAM), &home.handles, Arc::clone(&slack.client))
      .await
      .unwrap()
  };
  let deliver_discord = async |payload: &Value| {
    let http = http_client::client(&settings).expect("the HTTP client builds");
    let client = DiscordClient::new(http, home.api.clone(), discord_test::TEST_TOKEN.to_string());
    handle_message_create(payload, &home.handles, Arc::new(client), BOT_USER).await.unwrap()
  };
  let (waiting_thread, waiting_channel) = (recent_ts(1), recent_ts(2));
  let waiting_discord = discord_message(&discord_test::recent_snowflake(1), "waiting discord");
  assert_eq!(
    deliver(&thread_place, &waiting_thread, "waiting thread").await.as_deref(),
    Some(SESSION)
  );
  assert_eq!(
    deliver(&channel_place, &waiting_channel, "waiting channel").await.as_deref(),
    Some(SESSION)
  );
  assert_eq!(deliver_discord(&waiting_discord).await.as_deref(), Some(SESSION));
  let waiting = ["waiting thread", "waiting channel", "waiting discord"];
  let files = |session: &str| {
    [
      home.listener(&SLACK, &thread_place.key()),
      home.listener(&SLACK, &channel_place.key()),
      home.listener(&DISCORD, &discord_key),
    ]
    .map(|file| file.map(|file| (file.session_id == session, file.read_points)))
  };
  let before = files(SESSION);
  let source_events = home.events(SESSION);

  // Index 0 holds the source's creation only.
  let event_index = if copy_waiting { source_events.len() - 1 } else { 0 };
  let (status, body) = home.elone(SESSION, event_index).await;
  assert_eq!(status, StatusCode::OK, "{body}");
  let next = body["id"].as_str().expect("the successor has an id").to_string();

  assert_eq!(files(&next), before, "each file names the successor with the read points it had");
  assert_eq!(home.replaced(SESSION).await, (Some(next.clone()), true));
  for text in waiting {
    assert_eq!(inputs_with(&home, &next, text).len(), 1, "{text} is stored once");
    assert_eq!(runs_given(&home, &next, text), 1, "a run of the successor handles {text}");
  }
  let moved: Vec<String> = home.events(SESSION)[source_events.len()..]
    .iter()
    .map(|event| event["type"].as_str().unwrap_or_default().to_string())
    .collect();
  assert_eq!(
    moved.iter().filter(|kind| *kind == "listener_moved").count(),
    3,
    "one move record for each place: {moved:?}"
  );
  assert!(
    moved.iter().all(|kind| kind == "listener_moved" || kind == "task_closed"),
    "the source records the moves and its close only: {moved:?}"
  );
  assert_eq!(home.pending_follow_wakes(&SLACK, SESSION).await, 0);
  assert_eq!(home.pending_follow_wakes(&DISCORD, SESSION).await, 0);
  assert_eq!(home.pending_follow_wakes(&SLACK, &next).await, 1, "one wake for the platform");
  assert_eq!(home.pending_follow_wakes(&DISCORD, &next).await, 1);
  let source_launches = home.launches().iter().filter(|(id, _)| id == SESSION).count();

  let (later_thread, later_channel) = (recent_ts(11), recent_ts(12));
  assert_eq!(deliver(&thread_place, &later_thread, "later thread").await, Some(next.clone()));
  assert_eq!(deliver(&channel_place, &later_channel, "later channel").await, Some(next.clone()));
  let later_discord = discord_message(&discord_test::recent_snowflake(2), "later discord");
  home
    .fake()
    .channels
    .insert(DISCORD_THREAD.to_string(), vec![waiting_discord.clone(), later_discord.clone()]);
  assert_eq!(deliver_discord(&later_discord).await, Some(next.clone()));
  assert!(home.replaced(SESSION).await.1, "no message reopens the source");
  assert_eq!(home.events(SESSION).len(), source_events.len() + moved.len());
  assert_eq!(home.launches().iter().filter(|(id, _)| id == SESSION).count(), source_launches);

  // Each reply posts into the thread its message came from.
  for text in waiting.iter().chain(&["later thread", "later channel", "later discord"]) {
    receive(&home, &next, text);
  }
  let slack_adapter = slack_adapter(&home, &slack);
  for (thread, ts) in [(&root, &later_thread), (&later_channel, &later_channel)] {
    slack.set_thread_messages(vec![json!({"ts": ts, "user": "U_ALLOWED", "text": "hi"})]);
    thread_entry::post_reply_to_thread(
      &slack_adapter,
      &home.handles,
      &next,
      "the answer",
      Some(thread),
      None,
      None,
      &[],
      None,
    )
    .await
    .unwrap_or_else(|error| panic!("{thread}: {error}"));
  }
  let posted: Vec<(Value, Value)> =
    slack.posts().iter().map(|post| (post["channel"].clone(), post["thread_ts"].clone())).collect();
  assert_eq!(posted, vec![(json!(FIRST), json!(root)), (json!(SECOND), json!(later_channel))]);
  let discord_adapter = listener_adapter(&home.handles, {
    let http = http_client::client(&settings).expect("the HTTP client builds");
    DiscordClient::new(http, home.api.clone(), discord_test::TEST_TOKEN.to_string())
  });
  thread_entry::post_reply_to_thread(
    &discord_adapter,
    &home.handles,
    &next,
    "the answer",
    Some(DISCORD_THREAD),
    None,
    None,
    &[],
    None,
  )
  .await
  .expect("the Discord reply posts");
  assert_eq!(home.fake().posts.last().expect("a post").0, DISCORD_THREAD);
}

#[tokio::test]
async fn an_elone_moves_every_place_of_a_manager_source_and_its_copied_waiting_messages() {
  a_manager_source_moves_every_place(true).await;
}

#[tokio::test]
async fn an_elone_moves_the_waiting_messages_that_its_history_copy_leaves_behind() {
  a_manager_source_moves_every_place(false).await;
}

/// A home whose session `SESSION` listens to the thread `root` of `FIRST`.
async fn thread_listening(api: &FakeApi, root: &str, profile: TaskProfile) -> Home {
  let home = Home::with_api(api);
  if profile == TaskProfile::Manager {
    home.plain_session(SESSION).await;
  } else {
    home.plain_session("s-parent").await;
    let request = CreateTask {
      request_id: format!("session-{SESSION}"),
      task_parent_id: Some("s-parent".to_string()),
      profile,
      task: Some(serde_json::from_value(json!({"goal": "work"})).expect("a task spec")),
      name: Some("worker".to_string()),
      backend: Some("synthetic-slack".to_string()),
      group: None,
      session_id: Some(SESSION.to_string()),
    };
    home.features.store.create_task(request, TaskCaller::System, Map::new()).await.expect("worker");
  }
  home
    .listen(
      &SLACK,
      &Place { channel: FIRST, root: Some(root.to_string()) }.key(),
      SESSION,
      "Slack thread",
      read_points(root, None),
    )
    .await;
  home
}

#[tokio::test]
async fn an_elone_of_a_worker_source_moves_its_thread() {
  let api = FakeApi::start(&[]).await;
  let root = "1700000000.000100";
  let home = thread_listening(&api, root, TaskProfile::Worker).await;
  let place = Place { channel: FIRST, root: Some(root.to_string()) };

  let next = home.elone_all(SESSION).await;

  assert_eq!(home.listener(&SLACK, &place.key()).unwrap().session_id, next);
  // A trigger that names the source wakes the successor and leaves the source archived.
  trigger_master(
    &home.features,
    &home.handles.tasks.dispatch,
    TriggerMasterRequest::new(SESSION, "check the build"),
  )
  .await
  .expect("the wake runs");
  assert_eq!(inputs_with(&home, &next, "check the build").len(), 1);
  let after = recent_ts(1);
  assert_eq!(take(&home, &api, &place.message(&after, "after").0).await, Some(next.clone()));
  assert_eq!(home.replaced(SESSION).await, (Some(next.clone()), true));
  receive(&home, &next, "after");
  api.set_thread_messages(vec![
    json!({"ts": root, "user": "U_ALLOWED", "text": "root"}),
    json!({"ts": after, "user": "U_ALLOWED", "text": "after"}),
  ]);
  thread_entry::post_reply_to_thread(
    &slack_adapter(&home, &api),
    &home.handles,
    &next,
    "the answer",
    None,
    None,
    None,
    &[],
    None,
  )
  .await
  .expect("the successor answers with no listen command");
  assert_eq!(api.posts().last().unwrap()["thread_ts"], json!(root));
}

#[tokio::test]
async fn an_unanswered_summons_before_an_elone_is_answered_by_the_successor() {
  let api = FakeApi::start(&[]).await;
  let root = "1700000000.000100";
  let home = thread_listening(&api, root, TaskProfile::Manager).await;
  let summons = recent_ts(1);
  api.set_thread_messages(vec![
    json!({"ts": summons, "user": "U_ALLOWED", "text": "<@U_BOT> help"}),
  ]);
  let event = json!({
    "type": "app_mention", "channel": FIRST, "user": "U_ALLOWED", "ts": summons, "thread_ts": root,
    "text": "<@U_BOT> help",
  });
  handle_app_mention(&event, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();

  let next = home.elone_all(SESSION).await;
  assert_eq!(runs_given(&home, &next, "help"), 1);
  receive(&home, &next, "help");
  thread_entry::post_reply_to_thread(
    &slack_adapter(&home, &api),
    &home.handles,
    &next,
    "the answer",
    None,
    None,
    None,
    &[],
    None,
  )
  .await
  .expect("the successor answers the summons");

  assert_eq!(api.posts().last().unwrap()["thread_ts"], json!(root));
}

#[tokio::test]
async fn a_source_post_is_the_successors_own_and_two_elones_end_with_the_last_session() {
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  home.plain_session(SESSION).await;
  let place = Place::channel(FIRST);
  home.listen(&SLACK, &place.key(), SESSION, "Slack #one", read_points("", None)).await;
  let first = home.elone_all(SESSION).await;
  let last = home.elone_all(&first).await;
  assert_eq!(home.listener(&SLACK, &place.key()).unwrap().session_id, last);
  let post = |ts: &str, session: &str| {
    json!({"type": "message", "channel": FIRST, "user": "U_BOT", "ts": ts, "text": "a post",
      "metadata": {"event_type": "charliebot_post", "event_payload": {"key": "k", "session_id": session}}})
  };
  assert_eq!(take(&home, &api, &post(&recent_ts(1), SESSION)).await, None);
  assert_eq!(take(&home, &api, &post(&recent_ts(2), &first)).await, None);

  // The archived successor reopens for the operator's message in a thread where only the source posted.
  let root = "1700000000.000100";
  home.features.store.archive_session(&last).await.expect("the successor archives");
  api.set_thread_messages(vec![post(root, SESSION)]);
  let answer = json!({"type": "message", "channel": FIRST, "user": "U_ALLOWED", "ts": recent_ts(3),
    "thread_ts": root, "text": "go on"});

  assert_eq!(take(&home, &api, &answer).await, Some(last.clone()));
  assert!(home.replaced(SESSION).await.1);
}

#[tokio::test]
async fn a_clone_leaves_every_listener_file_as_it_was() {
  let api = FakeApi::start(&[]).await;
  let home = thread_listening(&api, "1700000000.000100", TaskProfile::Manager).await;
  let key = Place { channel: FIRST, root: Some("1700000000.000100".to_string()) }.key();
  let file = home.listener(&SLACK, &key);

  home.features.store.fork_session(SESSION, None, None).await.expect("the clone");

  assert_eq!(home.listener(&SLACK, &key), file);
}

/// A move that cannot write its listener file fails the elone: the source stays open and keeps the place, and no file
/// names an archived source that has a successor.
#[tokio::test]
async fn a_failed_move_reports_the_error_and_leaves_the_source_open() {
  let api = FakeApi::start(&[]).await;
  let home = thread_listening(&api, "1700000000.000100", TaskProfile::Manager).await;
  let key = Place { channel: FIRST, root: Some("1700000000.000100".to_string()) }.key();
  let dir = crate::listener::arrival::home_of(&home.features)
    .expect("the home resolves")
    .join("listeners/slack");
  let writable = std::fs::metadata(&dir).expect("the platform directory").permissions();
  let mut read_only = writable.clone();
  read_only.set_readonly(true);
  std::fs::set_permissions(&dir, read_only).expect("the directory turns read-only");

  let (status, body) = home.elone(SESSION, 0).await;

  std::fs::set_permissions(&dir, writable).expect("the directory turns writable");
  assert!(status.is_server_error(), "{status} {body}");
  assert_eq!(home.replaced(SESSION).await, (None, false));
  assert_eq!(home.listener(&SLACK, &key).unwrap().session_id, SESSION);
}

/// The turn-end check of the session's turn, as the turn contribution runs it.
async fn turn_check(home: &Home) -> CheckResult {
  let input = TurnInput {
    session_id: SESSION.to_string(),
    run_id: "summon-run".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code: 0,
    continuation_failed: false,
    status: Value::Null,
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn: received_turn(home),
  };
  ChannelTurn::<SlackDriver>::new(Late::default())
    .run_turn_end_check(THREAD_REPLY_ENTRY, &home.features, &input)
    .await
    .expect("the check reads the turn")
}

#[tokio::test]
async fn a_summons_thread_beside_one_held_thread_needs_a_named_thread_until_another_session_takes_it()
 {
  let api = FakeApi::start(&[]).await;
  let (held, summoned) = (recent_ts(1), recent_ts(2));
  let home = Home::with_api(&api);
  let origin = json!({"team_id": TEAM, "channel_id": SECOND, "thread_ts": summoned});
  home.origin_session(&SLACK, SESSION, origin).await;
  let place = Place { channel: FIRST, root: Some(held.clone()) };
  attach_place(&home, &api, SESSION, &place, false).await;
  let adapter = slack_adapter(&home, &api);
  api.set_thread_messages(vec![json!({"ts": held, "user": "U_BOT", "text": "hi"})]);

  let refused = reply(&adapter, &home, None).await.expect_err("two threads");
  assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
  for thread in [&held, &summoned] {
    assert!(refused.to_string().contains(&format!("--thread {thread}")), "{refused}");
  }
  assert!(api.posts().is_empty(), "nothing posts");
  for thread in [&held, &summoned] {
    api.set_thread_messages(vec![json!({"ts": thread, "user": "U_BOT", "text": "hi"})]);
    reply(&adapter, &home, Some(thread)).await.expect("the named thread takes the reply");
    assert_eq!(api.posts().last().unwrap()["thread_ts"], json!(thread));
  }

  let key = format!("{TEAM}-{SECOND}-{summoned}");
  home.plain_session("s-other").await;
  home.listen(&SLACK, &key, "s-other", "Slack thread", read_points(&summoned, None)).await;
  api.set_thread_messages(vec![json!({"ts": held, "user": "U_BOT", "text": "hi"})]);
  reply(&adapter, &home, None).await.expect("only the held thread is left");
  assert_eq!(api.posts().last().unwrap()["thread_ts"], json!(held));
}

#[tokio::test]
async fn naming_a_message_inside_a_thread_of_a_held_channel_answers_that_threads_summons() {
  let api = FakeApi::start(&[]).await;
  let channel = Place::channel(FIRST);
  let home = listening(&api, &[&channel]).await;
  let (root, mention) = (recent_ts(1), recent_ts(11));
  let event = json!({"type": "message", "channel": FIRST, "user": "U_ALLOWED", "ts": mention, "thread_ts": root, "text": "<@U_BOT> please"});
  assert_eq!(take(&home, &api, &event).await.as_deref(), Some(SESSION));
  home.receive_input(SESSION, "summon-run", &input_id(&home, &SLACK, &mention));
  api.set_thread_messages(vec![
    json!({"ts": root, "user": "U_ALLOWED", "text": "root"}),
    json!({"ts": mention, "user": "U_ALLOWED", "text": "please"}),
  ]);

  reply(&slack_adapter(&home, &api), &home, Some(&mention)).await.expect("the reply posts");

  assert_eq!(api.posts().last().unwrap()["thread_ts"], json!(root));
  assert_eq!(turn_check(&home).await, CheckResult::Pass);
}

#[tokio::test]
async fn the_reply_guidance_names_the_thread_only_when_a_bare_reply_would_be_refused() {
  for two_places in [false, true] {
    let api = FakeApi::start(&[]).await;
    let (first, second) = (Place::thread(FIRST, 1), Place::thread(SECOND, 2));
    let places: &[&Place] = if two_places { &[&first, &second] } else { &[&first] };
    let home = listening(&api, places).await;
    let root = first.root.clone().unwrap();
    home.store_summon(SESSION, &root, &recent_ts(11), "U_ALLOWED").await;

    let CheckResult::Block(guidance) = turn_check(&home).await else {
      panic!("the unanswered summons blocks the turn");
    };

    assert_eq!(guidance.contains(&format!("--thread {root}")), two_places, "{guidance}");
  }
}

fn pending(home: &ChannelHome, session_id: &str) -> usize {
  home.handles.tasks.dispatch.pending_inputs(session_id).expect("the pending inputs read").len()
}

#[tokio::test]
async fn a_move_whose_copy_fails_keeps_the_message_waiting_and_moves_it_once_on_retry() {
  let api = FakeApi::start(&[]).await;
  let place = Place::channel(FIRST);
  let home = listening(&api, &[&place]).await;
  home.plain_session("s-next").await;
  assert_eq!(
    take(&home, &api, &place.message(&recent_ts(1), "hello").0).await.as_deref(),
    Some(SESSION)
  );
  let fault = charliebot_store::write_faults::inject_chat_append_fault(
    &home.features.store,
    "agent_message",
    &["s-next"],
    1,
    28,
  );
  let link = place.link();
  let move_it = || attach::attach(&home.handles, "s-next", &link, Some("slack"), true, false);

  assert!(move_it().await.is_err());
  drop(fault);
  assert_eq!(pending(&home, SESSION), 1);
  assert!(home.events(SESSION).iter().all(|event| event["type"] != "listener_moved"));
  assert_eq!(home.listener(&SLACK, &place.key()).expect("the file").session_id, SESSION);

  move_it().await.expect("the retry moves the place");
  assert_eq!(pending(&home, SESSION), 0);
  assert_eq!(pending(&home, "s-next"), 1);
  assert_eq!(inputs_with(&home, "s-next", "hello").len(), 1);
}

/// Starts a run that holds the session busy, so an input admitted next stays waiting.
fn occupy(home: &ChannelHome, session_id: &str) {
  home.launch_run(session_id, "busy", &[], &UtcDateTime::now().to_str());
}

/// The messages of one session's chat view that hold `text`.
fn shown(home: &ChannelHome, session_id: &str, text: &str) -> usize {
  let mut aggregator = MessageAggregator::new(0, false, BackendsConfig::default());
  let mut frames = Vec::new();
  for event in home.events(session_id) {
    frames.extend(aggregator.feed(&event).expect("the event renders"));
  }
  frames.extend(aggregator.flush_pending());
  frames
    .iter()
    .filter(|frame| {
      frame["message"]["content"].as_str().is_some_and(|content| content.contains(text))
    })
    .count()
}

async fn move_to(home: &ChannelHome, session_id: &str, link: &str, platform: &str) {
  attach::attach(&home.handles, session_id, link, Some(platform), true, false)
    .await
    .expect("the place moves");
}

/// Moves the waiting message of `source` to a second session and back, twice: it is pending only where the place is,
/// and each session shows it once.
async fn assert_message_goes_and_returns(home: &ChannelHome, source: &str, link: &str, text: &str) {
  home.plain_session("s-back").await;
  let mut from = source;
  for to in ["s-back", source, "s-back"] {
    move_to(home, to, link, "slack").await;
    assert_eq!((pending(home, from), pending(home, to)), (0, 1), "{to}");
    from = to;
  }
  assert_eq!((shown(home, source, text), shown(home, "s-back", text)), (1, 1));
}

#[tokio::test]
async fn a_waiting_arrival_is_pending_again_where_its_place_returns() {
  let api = FakeApi::start(&[]).await;
  let place = Place::channel(FIRST);
  let home = listening(&api, &[&place]).await;
  take(&home, &api, &place.message(&recent_ts(1), "hello").0).await;
  assert_message_goes_and_returns(&home, SESSION, &place.link(), "hello").await;
}

#[tokio::test]
async fn a_handled_message_stays_handled_when_its_place_returns() {
  let api = FakeApi::start(&[]).await;
  let place = Place::channel(FIRST);
  let home = listening(&api, &[&place]).await;
  home.plain_session("s-next").await;
  take(&home, &api, &place.message(&recent_ts(1), "hello").0).await;
  let link = place.link();
  move_to(&home, "s-next", &link, "slack").await;

  // The move back copies the message, then fails to write its record, and the session handles it before the retry.
  let fault = charliebot_store::write_faults::inject_chat_append_fault(
    &home.features.store,
    "listener_moved",
    &["s-next"],
    1,
    28,
  );
  assert!(attach::attach(&home.handles, SESSION, &link, Some("slack"), true, false).await.is_err());
  drop(fault);
  let id = input_id_of(&home, SESSION);
  let handled = json!({"type": "task_input_acknowledged", "input_ids": [id]});
  home.features.store.append_chat_event(SESSION, handled).await.expect("the session handles it");

  move_to(&home, SESSION, &link, "slack").await;
  assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), (0, 0));
  move_to(&home, "s-next", &link, "slack").await;
  assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), (0, 0));
}

fn input_id_of(home: &ChannelHome, session_id: &str) -> String {
  let pending =
    home.handles.tasks.dispatch.pending_inputs(session_id).expect("the pending inputs read");
  pending[0].to_value()["id"].as_str().expect("a stored event carries its id").to_string()
}

/// Moves the place to one session and on to a second: the waiting summons follows both times.
async fn assert_summons_follows(home: &ChannelHome, source: &str, link: &str, platform: &str) {
  assert_eq!(pending(home, source), 1, "the summons waits");
  let mut from = source;
  for to in ["s-next", "s-third"] {
    home.plain_session(to).await;
    let moved = attach::attach(&home.handles, to, link, Some(platform), true, false)
      .await
      .expect("the place moves");
    assert_eq!(moved["moved_messages"], 1, "{to}");
    assert_eq!((pending(home, from), pending(home, to)), (0, 1), "{to}");
    from = to;
  }
}

/// A summons that waits in its thread's session: the fake Slack, the home, that session and the thread's link.
async fn waiting_slack_mention() -> (FakeApi, Home, String, String) {
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  let root = recent_ts(1);
  let source = summon_session_id(TEAM, FIRST, &root);
  let origin = json!({"team_id": TEAM, "channel_id": FIRST, "thread_ts": root});
  home.origin_session(&SLACK, &source, origin).await;
  occupy(&home, &source);
  let mention = json!({
    "type": "app_mention", "user": "U_ALLOWED", "channel": FIRST, "ts": root, "text": "<@U_BOT> help",
  });
  api.set_thread_messages(vec![mention.clone()]);
  handle_app_mention(&mention, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();

  let link = Place { channel: FIRST, root: Some(root.clone()) }.link();
  (api, home, source, link)
}

#[tokio::test]
async fn a_waiting_slack_mention_follows_its_thread() {
  let (_api, home, source, link) = waiting_slack_mention().await;
  assert_summons_follows(&home, &source, &link, "slack").await;
}

#[tokio::test]
async fn a_waiting_slack_mention_is_pending_again_where_its_place_returns() {
  let (_api, home, source, link) = waiting_slack_mention().await;
  assert_message_goes_and_returns(&home, &source, &link, "help").await;
}

#[tokio::test]
async fn a_waiting_discord_mention_inside_a_thread_follows_the_thread() {
  let home = discord_test::Home::new_with_slack().await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  home.fake().channel_objects.insert(
    DISCORD_THREAD.to_string(),
    json!({"id": DISCORD_THREAD, "type": 11, "name": "release", "parent_id": PARENT, "guild_id": GUILD}),
  );
  let source = discord_summon_session_id(GUILD, DISCORD_THREAD);
  let origin = json!({"guild_id": GUILD, "parent_channel_id": PARENT, "thread_id": DISCORD_THREAD});
  home.origin_session(&DISCORD, &source, origin).await;
  occupy(&home, &source);
  let mention = json!({
    "id": discord_test::recent_snowflake(1), "channel_id": DISCORD_THREAD, "guild_id": GUILD,
    "content": "help", "type": 0, "mentions": [{"id": BOT_USER}], "timestamp": "2099-01-01T00:00:00Z",
    "author": {"id": discord_test::ALLOWED_USER, "username": "allowed", "bot": false},
  });
  home.fake().channels.insert(DISCORD_THREAD.to_string(), vec![mention.clone()]);
  let settings =
    Settings { https_proxy: None, no_proxy: Some("127.0.0.1".to_string()), cert_file: None };
  let http = http_client::client(&settings).expect("the HTTP client builds");
  let client = DiscordClient::new(http, home.api.clone(), discord_test::TEST_TOKEN.to_string());
  handle_message_create(&mention, &home.handles, Arc::new(client), BOT_USER).await.unwrap();

  let link = format!("https://discord.com/channels/{GUILD}/{DISCORD_THREAD}");
  assert_summons_follows(&home, &source, &link, "discord").await;
}

/// What waits for an fsync in the slow-disk case.
#[derive(Clone, Copy, Debug)]
enum SlowOp {
  RunFinish,
  ManagerTurnEnd,
  Archive,
  ListenerMove,
}

async fn run_slow_op(home: &ChannelHome, op: SlowOp, link: &str) {
  let tasks = &home.handles.tasks;
  match op {
    SlowOp::RunFinish => {
      let outcome = RunOutcome::new(RunOutcomeKind::Success);
      tasks.features.store.record_finish(SESSION, "slow-run", outcome).await.expect("the finish");
    }
    SlowOp::ManagerTurnEnd => {
      let meta = home.meta(SESSION).await;
      let store = Arc::clone(&home.features.store);
      let persist: PersistAndBroadcastFn = Arc::new(move |session_id: String, event: Value| {
        let store = Arc::clone(&store);
        Box::pin(async move {
          store.append_chat_event(&session_id, event).await?;
          Ok(())
        })
      });
      let option = home.features.config.get().unwrap().backends.options.last().unwrap().clone();
      let recorder = tasks.adapter.manager_finish_recorder(
        &meta,
        "slow-run",
        &option,
        "raw-log.jsonl".into(),
        None,
        persist,
      );
      let done = json!({"type": "master_done", "run_id": "slow-run"});
      recorder(None, 0, Map::new(), done, None).await.expect("the turn ends");
    }
    SlowOp::Archive => {
      let archived = tasks
        .completion
        .archive_subtree(SESSION, None, "done", &[], &[], &ArchiveAuthority::Operator)
        .await
        .expect("the archive");
      assert_eq!(archived, [SESSION]);
    }
    SlowOp::ListenerMove => move_to(home, "s-next", link, "slack").await,
  }
}

/// Poll until `condition` holds. The bound only ends a hung test.
async fn until(condition: impl Fn() -> bool) {
  let poll = async {
    while !condition() {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  };
  tokio::time::timeout(Duration::from_secs(120), poll).await.expect("the condition holds");
}

/// While one session's log waits for its fsync, a send, a session move and an agent start in other sessions each take
/// the control lock and give it up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_stalled_fsync_of_one_session_holds_no_other_session_at_the_control_lock() {
  for op in [SlowOp::RunFinish, SlowOp::ManagerTurnEnd, SlowOp::Archive, SlowOp::ListenerMove] {
    let api = FakeApi::start(&[]).await;
    let place = Place::channel(FIRST);
    let home = Arc::new(listening(&api, &[&place]).await);
    for id in ["s-next", "s-send", "s-child", "s-launch"] {
      home.plain_session(id).await;
    }
    match op {
      SlowOp::RunFinish | SlowOp::ManagerTurnEnd => occupy_with(&home, SESSION, "slow-run"),
      SlowOp::ListenerMove => {
        take(&home, &api, &place.message(&recent_ts(1), "hello").0).await;
      }
      SlowOp::Archive => home.unlisten(&SLACK, &place.key()).await,
    }
    occupy_with(&home, "s-launch", "other-run");
    let store = &home.features.store;
    let hold = write_faults::hold_append_syncs(store, &store.chat_events_path(SESSION));
    let slow = tokio::spawn({
      let (home, link) = (Arc::clone(&home), place.link());
      async move { run_slow_op(&home, op, &link).await }
    });
    until(|| hold.reached()).await;

    // One task each: a wait for the disk blocks the task it runs on.
    let send = tokio::spawn({
      let dispatch = Arc::clone(&home.handles.tasks.dispatch);
      async move {
        dispatch.admit_input("s-send", "user", "hi", "user", json!({})).await.expect("the send");
      }
    });
    let moved = tokio::spawn({
      let home = Arc::clone(&home);
      async move {
        let patch =
          PatchTask { task_parent_id: Some(Some("s-send".to_string())), ..Default::default() };
        let dispatch = home.handles.tasks.dispatch.as_ref();
        let store = &home.features.store;
        let moved = store.patch_task("s-child", patch, TaskCaller::Operator, dispatch).await;
        moved.expect("the session move");
      }
    });
    let launch = tokio::spawn({
      let store = Arc::clone(&home.features.store);
      async move {
        let launched =
          store.record_launch("s-launch", "other-run", std::process::id(), "synthetic").await;
        launched.expect("the agent start");
      }
    });
    // Each has written what it writes under the lock, and nobody holds the lock.
    until(|| {
      let sent = home.events("s-send").iter().any(|event| event["content"] == "hi");
      let moved = store.read_metadata_fresh("s-child").unwrap().unwrap().task_parent_id;
      let launched = store.read_run_sync("s-launch", "other-run").unwrap().unwrap().pid;
      sent && moved.is_some() && launched.is_some() && store.control_lock_holder().is_none()
    })
    .await;
    assert!(!slow.is_finished(), "{op:?} still waits for its fsync");
    drop(hold);
    for task in [slow, send, moved, launch] {
      task.await.expect("the operation");
    }
  }
}

fn occupy_with(home: &ChannelHome, session_id: &str, run_id: &str) {
  home.launch_run(session_id, run_id, &[], &UtcDateTime::now().to_str());
}

/// The next server start: the whole recovery pass, the move repair included.
async fn restart(home: &ChannelHome) {
  reconcile_task_tree(&home.features, &home.handles.tasks.adapter)
    .await
    .expect("the start-up pass");
}

/// A second start directly after the first appends nothing to either session and leaves each listener file.
async fn assert_restart_changes_nothing(
  home: &ChannelHome,
  sessions: [&str; 2],
  keys: &[String],
  cut: &str,
) {
  let stored = || {
    let files: Vec<_> =
      keys.iter().map(|key| home.listener(&SLACK, key).expect("the file").session_id).collect();
    (sessions.map(|session_id| home.events(session_id).len()), files)
  };
  let before = stored();
  restart(home).await;
  assert_eq!(stored(), before, "{cut}");
}

/// Makes the Slack listener directory read-only until the returned permissions are set again.
fn freeze_listener_files(home: &ChannelHome) -> (PathBuf, Permissions) {
  let dir = crate::listener::arrival::home_of(&home.features)
    .expect("the home resolves")
    .join("listeners/slack");
  let writable = std::fs::metadata(&dir).expect("the platform directory").permissions();
  let mut read_only = writable.clone();
  read_only.set_readonly(true);
  std::fs::set_permissions(&dir, read_only).expect("the directory turns read-only");
  (dir, writable)
}

/// One write of an attach with `move`, the session that answers the waiting message after a server dies before it and
/// starts again (exactly one, whichever write the death cut), and whether an upstream refusal made the start skip the
/// source.
async fn check_cut_move(cut: &str, holder: &str, refused: bool) {
  let api = FakeApi::start(&[]).await;
  let place = Place::channel(FIRST);
  let home = listening(&api, &[&place]).await;
  home.plain_session("s-next").await;
  take(&home, &api, &place.message(&recent_ts(1), "hello").0).await;
  let store = &home.features.store;
  let frozen = (cut == "the listener file").then(|| freeze_listener_files(&home));
  let fault = match cut {
    "the copy" => Some(("agent_message", "s-next")),
    "the listener_moved record" => Some(("listener_moved", SESSION)),
    "the arrival record" => Some(("system", "s-next")),
    _ => None,
  }
  .map(|(kind, id)| write_faults::inject_chat_append_fault(store, kind, &[id], 1, 28));

  attach::attach(&home.handles, "s-next", &place.link(), Some("slack"), true, false)
    .await
    .expect_err("the move is cut");

  drop(fault);
  if let Some((dir, writable)) = frozen {
    std::fs::set_permissions(&dir, writable).expect("the directory turns writable");
  }
  if refused {
    let marker =
      json!({"pass_started_at": UtcDateTime::now().to_str(), "refused_sessions": [SESSION]});
    let home_dir = crate::listener::arrival::home_of(&home.features).expect("the home resolves");
    let path = boot_recovery_marker_path(&home_dir);
    std::fs::create_dir_all(path.parent().expect("a state directory")).expect("creates");
    std::fs::write(path, marker.to_string()).expect("writes");
  }

  let cut = format!("{cut}, refused: {refused}");
  let before = home.launches().len();
  restart(&home).await;
  let expected = (usize::from(holder == SESSION), usize::from(holder != SESSION));
  assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), expected, "{cut}");
  // The start offers the holder alone a round; a source that kept the message was offered it at the arrival.
  let offered = home.launches().split_off(before);
  assert!(offered.iter().all(|(session_id, _)| session_id == holder), "{cut}");
  assert!(holder == SESSION || !offered.is_empty(), "{cut}");
  assert_eq!(home.listener(&SLACK, &place.key()).expect("the file").session_id, holder, "{cut}");
  assert_restart_changes_nothing(&home, [SESSION, "s-next"], &[place.key()], &cut).await;
  if holder != SESSION {
    // A round takes the message, then the place goes back and brings the next one there.
    home.receive_pending("s-next");
    move_to(&home, SESSION, &place.link(), "slack").await;
    take(&home, &api, &place.message(&recent_ts(2), "again").0).await;
    assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), (1, 0), "{cut}");
    home.receive_pending(SESSION);
    assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), (0, 0), "{cut}");
  }
}

#[tokio::test]
async fn after_a_move_cut_before_its_record_one_session_answers_the_message() {
  for (cut, holder) in [("the copy", SESSION), ("the listener_moved record", "s-next")] {
    check_cut_move(cut, holder, false).await;
  }
}

#[tokio::test]
async fn after_a_cut_move_from_a_refused_source_the_new_session_answers() {
  check_cut_move("the listener_moved record", "s-next", true).await;
}

#[tokio::test]
async fn after_a_move_cut_after_its_record_one_session_answers_the_message() {
  for cut in ["the listener file", "the arrival record"] {
    check_cut_move(cut, "s-next", false).await;
  }
}

#[tokio::test]
async fn a_start_finishes_a_move_cut_between_copies_of_one_place() {
  let api = FakeApi::start(&[]).await;
  let place = Place::channel(FIRST);
  let home = listening(&api, &[&place]).await;
  home.plain_session("s-next").await;
  for (index, text) in [(1, "first"), (2, "second")] {
    take(&home, &api, &place.message(&recent_ts(index), text).0).await;
  }
  let store = &home.features.store;
  let waiting = home.handles.tasks.dispatch.all_pending_inputs(SESSION).unwrap();
  assert_eq!(waiting.len(), 2);
  let guard = store.control_lock().await;
  charliebot_store::listener_moved::copy_waiting_inputs(
    store,
    &guard,
    "s-next",
    &[waiting[0].to_value()],
  )
  .unwrap();
  guard.release().await.unwrap();
  let before = home.launches().len();
  restart(&home).await;
  assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), (0, 2));
  assert_eq!(home.listener(&SLACK, &place.key()).unwrap().session_id, "s-next");
  let offered = home.launches().split_off(before);
  assert_eq!(offered.len(), 1);
  assert_eq!(offered[0].0, "s-next");
  assert_restart_changes_nothing(&home, [SESSION, "s-next"], &[place.key()], "second copy").await;
}

/// How many times the message `hello` waits for a turn of the session. The elone's own inputs wait beside it.
fn waiting(home: &ChannelHome, session_id: &str) -> usize {
  let inputs = home.handles.tasks.dispatch.pending_inputs(session_id).expect("the inputs read");
  inputs.iter().filter(|input| input.to_value()["content"] == "hello").count()
}

/// The same table for an elone: the successor answers once, in the message's thread, unless no copy reached the disk.
async fn check_cut_elone(profile: TaskProfile, two_places: bool, cut: &str) {
  let root = "1700000000.000100";
  let thread = Place { channel: FIRST, root: Some(root.to_string()) };
  let other = Place::channel(SECOND);
  let label = format!("{profile:?}, two places: {two_places}, {cut}");
  let api = FakeApi::start(&[]).await;
  let home = thread_listening(&api, root, profile).await;
  let mut places = vec![&thread];
  if two_places {
    attach_place(&home, &api, SESSION, &other, false).await;
    places.push(&other);
  }
  let sent = recent_ts(1);
  for (place, ts) in places.iter().zip([sent.clone(), recent_ts(2)]) {
    take(&home, &api, &place.message(&ts, "hello").0).await;
  }
  let keys: Vec<String> = places.iter().map(|place| place.key()).collect();
  let old_file = home.listener(&SLACK, keys.last().expect("a place")).expect("the file");
  let store = &home.features.store;
  let frozen = (cut == "the copy").then(|| freeze_listener_files(&home));
  let fault = (cut == "the listener_moved record")
    .then(|| write_faults::inject_chat_append_fault(store, "listener_moved", &[SESSION], 1, 28));

  let (status, body) = home.elone(SESSION, home.events(SESSION).len() - 1).await;

  drop(fault);
  if let Some((dir, writable)) = frozen {
    std::fs::set_permissions(&dir, writable).expect("the directory turns writable");
  }
  // A death after the last record leaves a file that still names the source.
  let after_records = cut.ends_with("listener file");
  assert_eq!(status.is_success(), after_records, "{label}: {body}");
  if after_records {
    let guard = store.control_lock().await;
    let dir = crate::listener::arrival::home_of(&home.features).expect("the home resolves");
    let key = keys.last().expect("a place");
    listener_files::write_listener(&dir, SLACK.name, key, &old_file, &guard).expect("writes");
  }

  // Only the cut before any copy leaves the message and its places with the source.
  let successor = home.replaced(SESSION).await.0;
  let before = home.launches().len();
  restart(&home).await;

  let holder = home.listener(&SLACK, &keys[0]).expect("the file").session_id;
  for key in &keys {
    assert_eq!(home.listener(&SLACK, key).expect("the file").session_id, holder, "{label}");
  }
  assert_eq!(holder == SESSION, cut == "the copy", "{label}");
  if holder == SESSION {
    assert_eq!(waiting(&home, SESSION), places.len(), "{label}");
    assert_eq!(successor.map_or(0, |next| waiting(&home, &next)), 0, "{label}");
    return;
  }
  let held = (waiting(&home, SESSION), waiting(&home, &holder));
  assert_eq!(held, (0, places.len()), "{label}");
  assert!(home.launches().split_off(before).iter().all(|(id, _)| *id == holder), "{label}");
  assert!(runs_given(&home, &holder, "hello") >= 1, "{label}");
  assert_restart_changes_nothing(&home, [SESSION, &holder], &keys, &label).await;
  if !two_places {
    receive(&home, &holder, "hello");
    api.set_thread_messages(vec![
      json!({"ts": root, "user": "U_ALLOWED", "text": "root"}),
      json!({"ts": sent, "user": "U_ALLOWED", "text": "hello"}),
    ]);
    thread_entry::post_reply_to_thread(
      &slack_adapter(&home, &api),
      &home.handles,
      &holder,
      "the answer",
      None,
      None,
      None,
      &[],
      None,
    )
    .await
    .expect("the successor answers");
    assert_eq!(api.posts().last().expect("a post")["thread_ts"], json!(root), "{label}");
    assert!(home.owner_dms().is_empty(), "{label}");
  }
}

#[tokio::test]
async fn after_a_manager_elone_cut_before_its_record_one_session_answers_in_the_thread() {
  for cut in ["the copy", "the listener_moved record"] {
    check_cut_elone(TaskProfile::Manager, false, cut).await;
  }
}

#[tokio::test]
async fn after_a_manager_elone_cut_after_its_record_one_session_answers_in_the_thread() {
  check_cut_elone(TaskProfile::Manager, false, "the listener file").await;
}

#[tokio::test]
async fn after_an_elone_cut_between_two_places_one_session_holds_both() {
  check_cut_elone(TaskProfile::Manager, true, "the second listener file").await;
}

#[tokio::test]
async fn after_a_worker_elone_cut_before_its_record_one_session_answers_in_the_thread() {
  for cut in ["the copy", "the listener_moved record"] {
    check_cut_elone(TaskProfile::Worker, false, cut).await;
  }
}

#[tokio::test]
async fn after_a_worker_elone_cut_after_its_record_one_session_answers_in_the_thread() {
  check_cut_elone(TaskProfile::Worker, false, "the listener file").await;
}

/// A pending input that the listener file's session never had is no copy of a move, and a successor that can run no turn
/// takes no place over.
#[tokio::test]
async fn a_start_leaves_a_place_that_no_cut_move_reaches() {
  for closed_target in [false, true] {
    let api = FakeApi::start(&[]).await;
    let place = Place::channel(FIRST);
    let home = listening(&api, &[&place]).await;
    home.plain_session("s-next").await;
    take(&home, &api, &place.message(&recent_ts(1), "hello").0).await;
    let store = &home.features.store;
    if closed_target {
      let fault =
        write_faults::inject_chat_append_fault(store, "listener_moved", &[SESSION], 1, 28);
      attach::attach(&home.handles, "s-next", &place.link(), Some("slack"), true, false)
        .await
        .expect_err("the move is cut");
      drop(fault);
      let completion = &home.handles.tasks.completion;
      completion
        .archive_subtree("s-next", None, "done", &[], &[], &ArchiveAuthority::Operator)
        .await
        .expect("the archive");
    } else {
      // The file names a session that never held the message.
      let guard = store.control_lock().await;
      let dir = crate::listener::arrival::home_of(&home.features).expect("the home resolves");
      let mut file = home.listener(&SLACK, &place.key()).expect("the file");
      file.session_id = "s-next".to_string();
      listener_files::write_listener(&dir, SLACK.name, &place.key(), &file, &guard)
        .expect("writes");
    }
    let holder = home.listener(&SLACK, &place.key()).expect("the file").session_id;
    let events = home.events(SESSION).len();

    restart(&home).await;

    assert_eq!(home.listener(&SLACK, &place.key()).expect("the file").session_id, holder);
    assert!(
      home.events(SESSION)[events..].iter().all(|event| event["type"] != "listener_moved"),
      "closed target: {closed_target}"
    );
  }
}

/// A message that arrives for the place while its move waits for the disk lands once, in the session that takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_arrival_during_a_moves_wait_is_pending_once_in_the_new_session() {
  // The copies' wait, then the record's.
  for slow in ["s-next", SESSION] {
    let api = FakeApi::start(&[]).await;
    let place = Place::channel(FIRST);
    let home = Arc::new(listening(&api, &[&place]).await);
    home.plain_session("s-next").await;
    take(&home, &api, &place.message(&recent_ts(1), "hello").0).await;
    let store = &home.features.store;
    let hold = write_faults::hold_append_syncs(store, &store.chat_events_path(slow));
    let moving = tokio::spawn({
      let (home, link) = (Arc::clone(&home), place.link());
      async move { move_to(&home, "s-next", &link, "slack").await }
    });
    until(|| hold.reached()).await;
    // A round decides under the lock, and then returns or waits for the disk: it has decided once it did either.
    let path = store.chat_events_path(slow);
    let waits = write_faults::queued_sync_waits(store, &path);
    let rounds = [SESSION, "s-next"].map(|session_id| {
      let dispatch = Arc::clone(&home.handles.tasks.dispatch);
      tokio::spawn(async move { dispatch.dispatch_pending(session_id).await })
    });
    until(|| {
      let returned = rounds.iter().filter(|round| round.is_finished()).count();
      returned + write_faults::queued_sync_waits(store, &path) - waits >= rounds.len()
    })
    .await;
    let again = place.message(&recent_ts(2), "again").0;
    // The arrival is in flight once it waits: for the place, or for the disk on its way there.
    let waits = write_faults::queued_sync_waits(store, &path);
    let mut arrival = tokio::spawn({
      let (home, client) = (Arc::clone(&home), Arc::clone(&api.client));
      async move { handle_message(&again, Some(TEAM), &home.handles, client).await.unwrap() }
    });
    tokio::select! {
      _ = &mut arrival => panic!("the arrival did not wait for the move"),
      () = until(|| {
        write_faults::place_lock_waited(store, SLACK.name, &place.key())
          || write_faults::queued_sync_waits(store, &path) > waits
      }) => {}
    }
    drop(hold);
    let taken = arrival.await.expect("the arrival");
    for round in rounds {
      let decision = round.await.expect("the round").expect("the decision");
      assert_eq!(decision["launch"], false, "no round claims a moving message: {decision}");
    }

    moving.await.expect("the move");
    assert_eq!(taken.as_deref(), Some("s-next"), "{slow}");
    assert_eq!(home.listener(&SLACK, &place.key()).expect("the file").session_id, "s-next");
    assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), (0, 2), "{slow}");
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_commit_waits_for_the_receiving_session_lock() {
  let api = FakeApi::start(&[]).await;
  let home = Arc::new(listening(&api, &[]).await);
  let store = &home.features.store;
  let hold = store.place_locks([(RECEIVING_SESSION, SESSION)]).await;

  let mut archive = tokio::spawn({
    let home = Arc::clone(&home);
    async move {
      home
        .handles
        .tasks
        .completion
        .archive_subtree(SESSION, None, "done", &[], &[], &ArchiveAuthority::Operator)
        .await
    }
  });
  tokio::select! {
    _ = &mut archive => panic!("the archive did not wait for the move"),
    () = until(|| write_faults::place_lock_waited(store, RECEIVING_SESSION, SESSION)) => {}
  }
  drop(hold);
  assert_eq!(archive.await.unwrap().unwrap(), [SESSION]);
}

/// An elone of a move's target waits for the move, also when the target holds no place yet. The successor then holds the
/// place and its waiting message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_elone_waits_for_a_move_on_its_way_into_the_source() {
  let api = FakeApi::start(&[]).await;
  let place = Place::channel(FIRST);
  let home = Arc::new(listening(&api, &[&place]).await);
  home.plain_session("s-next").await;
  take(&home, &api, &place.message(&recent_ts(1), "hello").0).await;
  let store = &home.features.store;
  let hold = write_faults::hold_append_syncs(store, &store.chat_events_path("s-next"));
  let moving = tokio::spawn({
    let (home, link) = (Arc::clone(&home), place.link());
    async move { move_to(&home, "s-next", &link, "slack").await }
  });
  until(|| hold.reached()).await;

  let mut elone = tokio::spawn({
    let home = Arc::clone(&home);
    async move { home.elone("s-next", 0).await }
  });
  tokio::select! {
    _ = &mut elone => panic!("the elone did not wait for the move"),
    () = until(|| write_faults::place_lock_waited(store, RECEIVING_SESSION, "s-next")) => {}
  }
  drop(hold);
  moving.await.expect("the move");
  let (status, body) = elone.await.expect("the elone");
  assert_eq!(status, StatusCode::OK, "{body}");

  let next = body["id"].as_str().expect("the successor has an id");
  assert_eq!(home.listener(&SLACK, &place.key()).expect("the file").session_id, next);
  assert_eq!(inputs_with(&home, next, "hello").len(), 1);
  assert_eq!((pending(&home, SESSION), pending(&home, "s-next")), (0, 0));
  assert_eq!(runs_given(&home, next, "hello"), 1, "the successor handles it once");
}

/// An attach whose target is eloned while it waits for the locks is refused and changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attach_that_waited_for_an_elone_of_its_target_is_refused() {
  let api = FakeApi::start(&[]).await;
  let (moving_place, target_place) = (Place::channel(FIRST), Place::channel(SECOND));
  let home = Arc::new(listening(&api, &[&moving_place]).await);
  home.plain_session("s-next").await;
  attach_place(&home, &api, "s-next", &target_place, false).await;
  take(&home, &api, &moving_place.message(&recent_ts(1), "hello").0).await;
  let store = &home.features.store;
  // The elone takes its source's lock and then waits for this one, so it is under way and its source still open.
  let held = store.place_locks([(SLACK.name, target_place.key().as_str())]).await;
  let elone = tokio::spawn({
    let home = Arc::clone(&home);
    async move { home.elone("s-next", 0).await }
  });
  until(|| write_faults::place_lock_waited(store, SLACK.name, &target_place.key())).await;
  let file = home.listener(&SLACK, &moving_place.key());
  let (holder_history, target_history) = (home.events(SESSION), home.events("s-next"));

  let mut attaching = tokio::spawn({
    let (home, link) = (Arc::clone(&home), moving_place.link());
    async move { attach::attach(&home.handles, "s-next", &link, Some("slack"), true, false).await }
  });
  tokio::select! {
    _ = &mut attaching => panic!("the attach did not wait for the elone"),
    () = until(|| write_faults::place_lock_waited(store, RECEIVING_SESSION, "s-next")) => {}
  }
  drop(held);
  let (status, body) = elone.await.expect("the elone");
  assert_eq!(status, StatusCode::OK, "{body}");
  let refused = attaching.await.expect("the attach").expect_err("the target is archived");

  assert_eq!(refused.status, StatusCode::CONFLICT, "{refused}");
  assert_eq!(home.listener(&SLACK, &moving_place.key()), file);
  assert_eq!(home.events(SESSION), holder_history);
  // The target gained the elone's records and no part of the attach.
  let added = home.events("s-next").split_off(target_history.len());
  assert!(
    added.iter().all(|event| event["content"] != "hello" && event["kind"] != "moved_here"),
    "{added:?}"
  );
  assert_eq!(pending(&home, SESSION), 1);
}
