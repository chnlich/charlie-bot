use std::sync::Mutex;

use axum::body::Body;
use axum::http::Request;
use charliebot_agents::test_scripted::{
  ScriptRecord, TOOL_CAPABLE_TYPE, TOOL_LESS_TYPE, register_scripted_types, scripted_config,
};
use charliebot_core::event_types;
use charliebot_services::test_home::features_with_config;
use charliebot_store::{
  CreateTask, StoreResult, TaskCaller, metadata::TaskProfile, session_channel,
};
use charliebot_tasks::dispatch::DispatchExecutor;
use charliebot_tasks::test_support::task_runtime_over;
use serde_json::Value;

use futures_util::future::BoxFuture;
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;

#[derive(Default)]
struct Agent(Notify);

impl DispatchExecutor for Agent {
  fn launch<'a>(
    &'a self,
    _: &'a str,
    inputs: &'a [ChatEvent],
    _: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      assert_eq!(inputs.len(), 1);
      self.0.notify_one();
      Ok(None)
    })
  }
}

fn event(content: &str) -> Value {
  json!({"type":"user","actor":"user","request_id":"post","content":content})
}

fn sorted_keys(value: &Value) -> Vec<&str> {
  let mut keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
  keys.sort_unstable();
  keys
}

#[test]
fn only_typed_web_messages_with_three_words_pass() {
  for text in [
    "",
    "once",
    "two words!",
    "https://example.org/a https://example.org/b https://example.org/c",
    "真的？",
  ] {
    assert!(input::message(&event(text).into()).is_none());
  }
  assert!(input::message(&event("为什么？").into()).is_some());
  for (key, value) in [
    ("input_mode", "talk"),
    ("type", "agent_message"),
    ("type", "scheduled_trigger"),
    ("actor", "agent"),
    ("from_session", "other"),
  ] {
    let mut other = event("Show the timeline");
    other[key] = json!(value);
    assert!(input::message(&other.into()).is_none());
  }
  let mut platform = event("Show the timeline");
  platform["request_id"] = Value::Null;
  assert!(input::message(&platform.into()).is_none());
}

#[test]
fn switch_check_messages_are_not_typed() {
  for prefix in
    [event_types::SWITCH_PROBE_REQUEST_PREFIX, event_types::SWITCH_CHAT_CHECK_REQUEST_PREFIX]
  {
    for request_id in [format!("{prefix}s-1"), format!("{prefix}s-1:mark")] {
      let mut check = event("Show the timeline");
      check["source_session_id"] = json!("s-1");
      check["request_id"] = json!(request_id);
      let check: ChatEvent = check.into();
      assert!(input::message(&check).is_none());
      assert!(input::dialog(&check).is_none());
    }
    let mut other = event("Show the timeline");
    other["source_session_id"] = json!("s-1");
    other["request_id"] = json!(format!("{prefix}s-2:mark"));
    assert!(input::message(&other.into()).is_some());
  }
  let mut typed = event("Show the timeline");
  typed["source_session_id"] = json!("s-1");
  assert!(input::message(&typed.into()).is_some());
}

#[test]
fn only_authored_answers_count() {
  let diff = "[Diff comments · sample · a..b @ 1234567] (1)\n\n1. src:9 (right)\n   ▸ \"result\"\n   ↳ Return the error";
  assert_eq!(input::message(&event(diff).into()).unwrap(), "\"result\"\nReturn the error");
  let picks = "[Artifact comments · chart.html] (2)\n\n1. ▸ Q2\n   ↳ Display all changes";
  let click = "[Status · Waiting on you]\n\n1. ▸ A long review item\n   ↳ ";
  let message = |s: &str| input::message(&event(s).into());
  assert!(message(picks).is_none());
  assert!(message(&format!("{picks}\n\n2. ▸ A long quote\n   ↳ fine")).is_none());
  assert_eq!(
    message(&format!("{picks}\n\n2. ▸ \"Page size\"\n   ↳ Which size works?")).unwrap(),
    "\"Page size\"\nWhich size works?"
  );
  assert!(message(&format!("{click}Update\n   ↳ Update this item")).is_none());
  assert_eq!(
    message(&format!("{click}Reply\n   ↳ Try another\n   graph")).unwrap(),
    "Try another\ngraph"
  );
}

#[tokio::test(start_paused = true)]
async fn timeout_and_invalid_answers_produce_no_line() {
  assert_eq!(answer("id", std::future::pending()).await.err(), Some("timeout"));
  for raw in [
    "bad",
    "{}",
    r#"{"skip":true}"#,
    r#"{"en":"hello","why":""}"#,
    r#"{"en":" \n\t ","why":"fine"}"#,
    r#"{"en":"fine","why":"\n"}"#,
  ] {
    assert!(answer("id", async { Ok(raw.into()) }).await.is_err());
  }
}

#[tokio::test(start_paused = true)]
async fn a_wrapped_answer_gives_one_line_and_no_work_keys() {
  let line = answer("id", async {
    Ok(
      r#"{"draft":"First try.","fix":"tense","en":"**Did** the suite\n\npass?","why":"Ask about one run.\nIt names the check."}"#
        .to_string(),
    )
  })
  .await
  .unwrap();
  assert_eq!(line.en, "**Did** the suite pass?");
  assert_eq!(line.why, "Ask about one run. It names the check.");
  let value = serde_json::to_value(&line).unwrap();
  assert_eq!(sorted_keys(&value), ["en", "event_id", "why"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_replayed_send_writes_one_private_line() {
  check_send(None).await;
  check_send(Some(TOOL_CAPABLE_TYPE)).await;
  check_send(Some(TOOL_LESS_TYPE)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_wrapped_answer_is_stored_as_one_line() {
  let Some((line, rows, frame)) = check_send_answer(
    Some(TOOL_LESS_TYPE),
    r#"{"draft":"First try.","fix":"tense","en":"**Did** the suite\n\npass?","why":"Ask about one run.\nIt names the check."}"#,
  )
  .await
  else {
    panic!("the tool-less send writes a line");
  };
  assert_eq!(line.en, "**Did** the suite pass?");
  assert_eq!(line.why, "Ask about one run. It names the check.");
  let row = serde_json::from_str::<Value>(&rows).unwrap();
  assert_eq!(sorted_keys(&row), ["en", "event_id", "why"]);
  assert_eq!(frame["type"], "english_line");
  assert_eq!(sorted_keys(&frame), ["en", "event_id", "type", "why"]);
}

#[tokio::test]
async fn switch_check_messages_start_no_call() {
  let home = tempfile::tempdir().unwrap();
  let mut hooks = RuntimeHooks::new();
  let runtime = Late::new();
  let record = Arc::new(ScriptRecord::default());
  register(&mut hooks, &runtime).unwrap();
  register_scripted_types(
    &mut hooks,
    Arc::new(|_| Ok(r#"{"en":"**Show** the timeline.","why":"Name the action."}"#.into())),
    Arc::clone(&record),
  )
  .unwrap();
  let cfg = scripted_config(
    home.path(),
    &[("sample", TOOL_LESS_TYPE)],
    &[],
    &[(CallClass::English, "sample")],
  );
  let features =
    features_with_config(home.path(), home.path(), Default::default(), cfg, Arc::new(hooks));
  let tasks = task_runtime_over(features.clone());
  runtime.set(tasks.clone());
  let store = &features.store;
  let id = store
    .create_task(
      CreateTask {
        request_id: "sample-task".into(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Testing".into()),
        backend: Some("sample".into()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Default::default(),
    )
    .await
    .unwrap()
    .id;
  for (n, prefix) in
    [event_types::SWITCH_PROBE_REQUEST_PREFIX, event_types::SWITCH_CHAT_CHECK_REQUEST_PREFIX]
      .into_iter()
      .enumerate()
  {
    let check = json!({
      "type": "user",
      "actor": "user",
      "id": format!("check-{n}"),
      "source_session_id": id.as_str(),
      "request_id": format!("{prefix}{id}:mark-{n}"),
      "content": format!("Probe marker {n} stands here"),
    });
    let stored = store.append_chat_event(&id, check).await.unwrap();
    assert!(input::dialog(&stored).is_none());
    assert_eq!(suggest(tasks.clone(), stored).await, Err("input"));
  }
  assert!(record.calls().is_empty());
  let plain = json!({
    "type": "user",
    "actor": "user",
    "id": "plain-1",
    "source_session_id": id.as_str(),
    "request_id": "ordinary-1",
    "content": "Which test fail?",
  });
  let stored = store.append_chat_event(&id, plain).await.unwrap();
  suggest(tasks, stored).await.unwrap();
  assert_eq!(record.calls().len(), 1);
  let call = &record.calls()[0];
  assert!(call.prompt.contains("Which test fail?"));
  assert!(!call.prompt.contains("Probe marker"));
  let rows = std::fs::read_to_string(data_dir(&store.session_dir(&id)).join(FILE)).unwrap();
  assert_eq!(rows.lines().count(), 1);
  let line: Line = serde_json::from_str(&rows).unwrap();
  assert_eq!(line.event_id, "plain-1");
}

const ANSWER: &str = r#"{"en":"**Which** test failed?","why":"Ask about a particular test."}"#;

async fn check_send(backend: Option<&str>) {
  let _ = check_send_answer(backend, ANSWER).await;
}

async fn check_send_answer(
  backend: Option<&str>,
  answer: &'static str,
) -> Option<(Line, String, Value)> {
  let home = tempfile::tempdir().unwrap();
  let mut hooks = RuntimeHooks::new();
  let runtime = Late::new();
  let record = Arc::new(ScriptRecord::default());
  register(&mut hooks, &runtime).unwrap();
  // The model answers only after the send is checked. The bound ends a run whose send waited for it.
  let (release, held) = std::sync::mpsc::channel::<()>();
  let held = Mutex::new(held);
  register_scripted_types(
    &mut hooks,
    Arc::new(move |_| {
      held.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
      Ok(answer.into())
    }),
    record.clone(),
  )
  .unwrap();
  let cfg = scripted_config(
    home.path(),
    &[("sample", backend.unwrap_or(TOOL_LESS_TYPE))],
    &[],
    if backend.is_some() { &[(CallClass::English, "sample")] } else { &[] },
  );
  let features =
    features_with_config(home.path(), home.path(), Default::default(), cfg, Arc::new(hooks));
  let tasks = task_runtime_over(features.clone());
  runtime.set(tasks.clone());
  let store = &features.store;
  let id = store
    .create_task(
      CreateTask {
        request_id: "sample-task".into(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Testing".into()),
        backend: Some("sample".into()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Default::default(),
    )
    .await
    .unwrap()
    .id;
  store
    .append_chat_event(
      &id,
      json!({"type":"web_reply", "id":"earlier", "content":"The parser failed."}),
    )
    .await
    .unwrap();
  let mut frames = store.subscribe(&session_channel(&id));
  let agent = Arc::new(Agent::default());
  tasks.dispatch.set_executor(Some(agent.clone()));
  let router = charliebot_tasks::routes::routes(&tasks);
  tokio::time::timeout(Duration::from_secs(3), async {
    for _ in 0..2 {
      let post = Request::post(format!("/api/chat/{id}/message"))
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"content":"Which test fail?","request_id":"post"}"#))
        .unwrap();
      let response = router.clone().oneshot(post).await.unwrap();
      assert_eq!(response.status(), StatusCode::ACCEPTED);
    }
    agent.0.notified().await;
  })
  .await
  .unwrap();
  if backend != Some(TOOL_LESS_TYPE) {
    let input = store.load_chat_events_shared_sync(&id).unwrap();
    let post = input
      .iter()
      .find(|e| e.get("request_id").and_then(ChatEvent::as_str) == Some("post"))
      .unwrap();
    let result = suggest(tasks, (**post).clone()).await;
    if backend.is_none() {
      assert!(result.is_ok());
    } else {
      assert_eq!(result, Err("backend"));
    }
    assert!(record.calls().is_empty());
    assert_eq!(record.tool_capable_builds(), 0);
    assert!(!data_dir(&store.session_dir(&id)).join(FILE).exists());
    return None;
  }
  let before = store.get_session(&id).await.unwrap().unwrap();
  release.send(()).unwrap();
  let frame = tokio::time::timeout(Duration::from_secs(3), async {
    loop {
      let frame: Value = serde_json::from_str(&frames.recv().await.unwrap()).unwrap();
      if frame["type"] == "english_line" {
        break frame;
      }
    }
  })
  .await
  .unwrap();
  assert_eq!(record.calls().len(), 1);
  assert!(record.calls()[0].prompt.contains("The parser failed."));
  let rows = std::fs::read_to_string(data_dir(&store.session_dir(&id)).join(FILE)).unwrap();
  assert_eq!(rows.lines().count(), 1);
  let line: Line = serde_json::from_str(&rows).unwrap();
  assert_eq!(frame["event_id"], line.event_id);
  let after = store.get_session(&id).await.unwrap().unwrap();
  assert_eq!(after.has_unread, before.has_unread);
  assert_eq!(after.updated_at, before.updated_at);
  let mut headers = HeaderMap::new();
  headers.insert(charliebot_core::run_token::CALLER_SESSION_HEADER, "sample".parse().unwrap());
  assert_eq!(
    read(State(tasks.clone()), Path(id.clone()), headers).await.status(),
    StatusCode::FORBIDDEN
  );
  let history = store.load_chat_events_shared_sync(&id).unwrap();
  assert!(!history.iter().any(|e| e.to_value().to_string().contains(&line.en)));
  assert_eq!(read(State(tasks), Path(id), HeaderMap::new()).await.status(), StatusCode::OK);
  Some((line, rows, frame))
}
