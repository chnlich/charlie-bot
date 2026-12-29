//! The route where the queue's record holds nothing, so the backend's files prove the last request: the Claude
//! backend's transcripts after a restart, and the Codex backend's rollouts always.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use charliebot_backends::drivers::codex::CodexHost;
use charliebot_backends::drivers::{anthropic_compatible, openai_compatible};
use charliebot_services::backend::{CLAUDE_ACCOUNT_FIELD, Env};
use charliebot_services::{RuntimeHooks, test_home};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_tasks::master_state::{RequestIdentity, RunTracking};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;
use http::Request;
use serde_json::{Value, json};
use tempfile::TempDir;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;

const NATIVE_ID: &str = "11111111-2222-3333-4444-555555555555";
const MODEL: &str = "claude-fable-5-1";

/// The time `minutes` ago, as transcripts and session logs write it.
fn ago(minutes: i64) -> String {
  UtcDateTime::from(OffsetDateTime::now_utc() - Duration::minutes(minutes)).to_str()
}

fn request_row(minutes: i64, model: &str, tokens: u64) -> String {
  json!({"parentUuid": null, "isSidechain": false, "type": "assistant", "timestamp": ago(minutes),
    "message": {"model": model, "usage": {"input_tokens": 0, "cache_read_input_tokens": tokens}}})
  .to_string()
}

fn compaction_row(minutes: i64) -> String {
  json!({"type": "system", "subtype": "compact_boundary", "timestamp": ago(minutes)}).to_string()
}

/// The option types that run Claude Code against their own endpoint.
const ENDPOINT_TYPES: [&str; 2] = ["cc-anthropic-compatible", "cc-openai-compatible"];

/// An endpoint option whose entry sets no side question limit.
const NO_LIMIT: &str = "no-limit";

/// A home, with two listed logins or none, and a `claude` that answers every side question. It holds the `fable`
/// option, one option per endpoint type, named by its type, with a 10-minute limit, and [`NO_LIMIT`].
struct Home {
  dir: TempDir,
  tasks: Arc<TaskRuntime>,
}

impl Home {
  fn new(pooled: bool) -> Self {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude = root.join("bin/claude");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    let result = json!({"type": "result", "result": "answer", "usage": {"output_tokens": 1}});
    fs::write(&claude, format!("#!/bin/sh\ncat >/dev/null\necho '{result}'\n")).unwrap();
    fs::set_permissions(&claude, Permissions::from_mode(0o755)).unwrap();

    let logins: String = ["a", "b"]
      .map(|login| {
        let login_dir = root.join(login);
        fs::create_dir_all(&login_dir).unwrap();
        let credentials = r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#;
        fs::write(login_dir.join(".credentials.json"), credentials).unwrap();
        format!("    - {{label: {login}, config_dir: '{}'}}\n", login_dir.display())
      })
      .concat();
    let (account, accounts) = if pooled {
      (", account: a", format!("accounts:\n  claude:\n{logins}"))
    } else {
      ("", String::new())
    };
    let config = format!(
      "server:\n  session_memory_max_mb: 0\n  session_tasks_max: 0\nbackends:\n  options:\n    - {{id: fable, label: Fable, \
       type: cc-claude, model: {MODEL}{account}}}\n\
       \x20   - {{id: cc-anthropic-compatible, label: A, type: cc-anthropic-compatible, model: {MODEL}, \
       api_base: 'http://127.0.0.1:9', context_window: 200000, side_question_minutes: 10}}\n\
       \x20   - {{id: cc-openai-compatible, label: O, type: cc-openai-compatible, model: {MODEL}, \
       api_base: 'http://127.0.0.1:9', side_question_minutes: 10}}\n\
       \x20   - {{id: {NO_LIMIT}, label: N, type: cc-openai-compatible, model: {MODEL}, \
       api_base: 'http://127.0.0.1:9'}}\n{accounts}"
    );
    fs::write(root.join("config.yaml"), config).unwrap();
    fs::write(root.join("credentials.yaml"), "charliebot:\n  access_key: synthetic-access-key\n")
      .unwrap();
    let env = Env::from([
      ("PATH".to_string(), format!("{}:/bin:/usr/bin", root.join("bin").display())),
      ("HOME".to_string(), root.display().to_string()),
    ]);
    let mut registry = RuntimeHooks::new();
    let claude_driver = charliebot_backends::drivers::claude_code::register(&mut registry).unwrap();
    anthropic_compatible::register(&mut registry).unwrap();
    openai_compatible::register(&mut registry).unwrap();
    let features = test_home::features_at(root, root, env, Arc::new(registry));
    let tasks = task_runtime_over(features);
    claude_driver.bind_pool(Arc::clone(&tasks.pool)).unwrap();
    Self { dir, tasks }
  }

  /// An idle manager session that sits on login `a`, whose log's last request is `minutes` old.
  async fn session(&self, minutes: i64) {
    self.session_on("fable", minutes).await;
  }

  async fn session_on(&self, backend: &str, minutes: i64) {
    let mut meta = SessionMetadata::new("s", "S", TaskProfile::Manager);
    meta.backend = backend.to_string();
    meta.native_backend = Some(backend.to_string());
    meta.cc_session_id = Some(NATIVE_ID.to_string());
    meta.set_extra(CLAUDE_ACCOUNT_FIELD, json!("a"));
    let slots = self.tasks.features.hooks.metadata_slots();
    let path = self.tasks.features.store.metadata_path("s");
    fs::create_dir_all(path.parent().unwrap().join("data")).unwrap();
    fs::write(path, meta.to_json_string(&slots, true)).unwrap();
    let event = json!({"type": "assistant", "timestamp": ago(minutes)});
    self.tasks.features.store.append_chat_event("s", event).await.unwrap();
  }

  fn transcript(&self, login: &str, rows: &[&str]) {
    let path = self.dir.path().join(login).join(format!("projects/synthetic/{NATIVE_ID}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, rows.join("\n") + "\n").unwrap();
  }
}

/// `answered`, or the reason of the refusal.
async fn ask(tasks: &Arc<TaskRuntime>) -> String {
  let body = post(tasks).await;
  match body["answer"].as_str() {
    Some(_) => "answered".to_string(),
    None => body["reason"].as_str().unwrap_or_else(|| panic!("{body}")).to_string(),
  }
}

async fn post(tasks: &Arc<TaskRuntime>) -> Value {
  let request = Request::post("/api/sessions/s/side-question")
    .header("content-type", "application/json")
    .body(Body::from(json!({"question": "why?"}).to_string()))
    .unwrap();
  let response = crate::entry::routes(Arc::clone(tasks)).oneshot(request).await.unwrap();
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  serde_json::from_slice(&body).unwrap()
}

/// The reason and the sentence of a refusal.
async fn refusal(tasks: &Arc<TaskRuntime>) -> (String, String) {
  let body = post(tasks).await;
  let text = |key: &str| body[key].as_str().unwrap_or_else(|| panic!("{body}")).to_string();
  (text("reason"), text("detail"))
}

/// The answer of a restarted server, for a session whose log's last event is `logged` minutes old and whose logins
/// hold the transcripts `on_a` and `on_b`.
async fn after_restart(pooled: bool, logged: i64, on_a: &[&str], on_b: &[&str]) -> String {
  let home = Home::new(pooled);
  home.session(logged).await;
  for (login, rows) in [("a", on_a), ("b", on_b)] {
    if !rows.is_empty() {
      home.transcript(login, rows);
    }
  }
  ask(&home.tasks).await
}

#[tokio::test]
async fn a_warm_unchanged_session_is_answered() {
  let (old, warm) = (request_row(30, MODEL, 100), request_row(5, MODEL, 100));
  assert_eq!(after_restart(true, 5, &[&warm], &[]).await, "answered");
  // An older copy that an earlier switch left behind does not blur the login.
  assert_eq!(after_restart(true, 5, &[&warm], &[&old]).await, "answered");
}

#[tokio::test]
async fn a_last_request_on_another_login_is_refused() {
  let (old, warm) = (request_row(30, MODEL, 100), request_row(5, MODEL, 100));
  assert_eq!(after_restart(true, 5, &[&old], &[&warm]).await, "account_or_model_changed");
}

#[tokio::test]
async fn a_last_request_on_another_model_is_refused() {
  let other = request_row(5, "claude-other", 100);
  assert_eq!(after_restart(true, 5, &[&other], &[]).await, "account_or_model_changed");
}

#[tokio::test]
async fn a_login_the_files_cannot_prove_is_refused() {
  let warm = request_row(5, MODEL, 100);
  // No option pins a login.
  assert_eq!(after_restart(false, 5, &[], &[]).await, "request_unverified");
  // The conversation switched logins and has made no request since: both copies hold the same last one.
  assert_eq!(after_restart(true, 5, &[&warm], &[&warm]).await, "request_unverified");
  // A compaction left a prefix that no request has cached.
  assert_eq!(after_restart(true, 5, &[&warm, &compaction_row(1)], &[]).await, "request_unverified");
}

#[tokio::test]
async fn a_request_over_an_hour_old_has_an_expired_cache() {
  let old = request_row(120, MODEL, 100);
  assert_eq!(after_restart(true, 120, &[&old], &[]).await, "cache_expired");
  assert_eq!(after_restart(false, 120, &[], &[]).await, "cache_expired");
}

#[tokio::test]
async fn a_run_without_a_model_request_is_not_the_last_request() {
  // What the CLI writes for an error of its own. The session log times it; no request ran.
  let error = request_row(1, "<synthetic>", 0);
  assert_eq!(after_restart(true, 1, &[&request_row(5, MODEL, 100), &error], &[]).await, "answered");
  assert_eq!(
    after_restart(true, 1, &[&request_row(120, MODEL, 100), &error], &[]).await,
    "cache_expired"
  );
}

/// An endpoint option has no login to compare: its transcript, in the CLI's own directory, proves the model.
#[tokio::test]
async fn an_endpoint_option_is_refused_only_for_what_its_transcript_shows() {
  for backend in ENDPOINT_TYPES {
    for (rows, logged, want) in [
      (vec![request_row(5, MODEL, 100)], 5, "answered"),
      (vec![request_row(5, "other-model", 100)], 5, "account_or_model_changed"),
      (vec![request_row(5, MODEL, 100), compaction_row(1)], 5, "request_unverified"),
      (vec![], 5, "request_unverified"),
      (vec![request_row(120, MODEL, 100)], 120, "cache_expired"),
    ] {
      // A login pool beside the option changes nothing for it.
      let home = Home::new(true);
      home.session_on(backend, logged).await;
      if !rows.is_empty() {
        let rows = rows.iter().map(String::as_str).collect::<Vec<_>>();
        home.transcript(".claude", &rows);
      }
      assert_eq!(ask(&home.tasks).await, want, "{backend}: {rows:?}");
    }
  }
}

#[tokio::test]
async fn an_endpoint_option_takes_questions_for_the_minutes_its_entry_states() {
  for backend in ENDPOINT_TYPES {
    for (minutes, want) in [(9, "answered"), (11, "cache_expired")] {
      let home = Home::new(false);
      home.session_on(backend, minutes).await;
      home.transcript(".claude", &[&request_row(minutes, MODEL, 100)]);
      assert_eq!(ask(&home.tasks).await, want, "{backend}: {minutes}");
      if want == "cache_expired" {
        let (_, detail) = refusal(&home.tasks).await;
        assert!(detail.contains("10 minutes"), "{detail}");
      }
    }
  }
}

#[tokio::test]
async fn an_endpoint_option_without_a_limit_takes_no_side_question() {
  let home = Home::new(false);
  home.session_on(NO_LIMIT, 1).await;
  home.transcript(".claude", &[&request_row(1, MODEL, 100)]);
  assert_eq!(ask(&home.tasks).await, "not_supported");
}

#[tokio::test]
async fn the_button_shows_for_the_endpoint_options_with_a_limit() {
  let home = Home::new(false);
  let ids = crate::entry::side_question_options(&home.tasks.features).unwrap();
  let ids = serde_json::to_value(ids).unwrap();
  assert_eq!(ids, json!(["fable", ENDPOINT_TYPES[0], ENDPOINT_TYPES[1]]));
}

const THREAD_ID: &str = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";

/// A home with three Codex options, on two logins and two models, and a `codex` that answers every side question.
struct CodexHome {
  dir: TempDir,
  tasks: Arc<TaskRuntime>,
}

impl CodexHome {
  fn new() -> Self {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let codex = root.join("bin/codex");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    let answer =
      json!({"type": "item.completed", "item": {"type": "agent_message", "text": "answer"}});
    let done = json!({"type": "turn.completed",
      "usage": {"input_tokens": 210, "cached_input_tokens": 190, "output_tokens": 3}});
    fs::write(&codex, format!("#!/bin/sh\ncat >/dev/null\necho '{answer}'\necho '{done}'\n"))
      .unwrap();
    fs::set_permissions(&codex, Permissions::from_mode(0o755)).unwrap();

    let config = format!(
      "server:\n  session_memory_max_mb: 0\n  session_tasks_max: 0\nbackends:\n  options:\n    - {{id: main, label: M, \
       type: codex, model: gpt-6.3-astra}}\n    - {{id: other-login, label: O, type: codex, model: gpt-6.3-astra, \
       account: b}}\n    - {{id: other-model, label: N, type: codex, model: gpt-6-luna}}\naccounts:\n  codex:\n    - \
       {{label: b, config_dir: '{}'}}\n",
      root.join("b").display()
    );
    fs::write(root.join("config.yaml"), config).unwrap();
    let bin = root.join("bin").display().to_string();
    let env = Env::from([("PATH".to_string(), format!("{bin}:/bin:/usr/bin"))]);
    let mut registry = RuntimeHooks::new();
    let host = CodexHost { home: root.to_path_buf(), path: bin };
    charliebot_backends::drivers::codex::register_with_host(&mut registry, &host).unwrap();
    let features = test_home::features_at(root, root, env, Arc::new(registry));
    let tasks = task_runtime_over(features);
    Self { dir, tasks }
  }

  /// An idle manager session on option `backend`, whose conversation the option `main` ran `minutes` ago.
  async fn session(&self, backend: &str, minutes: i64) {
    let mut meta = SessionMetadata::new("s", "S", TaskProfile::Manager);
    meta.backend = backend.to_string();
    meta.native_backend = Some("main".to_string());
    meta.cc_session_id = Some(THREAD_ID.to_string());
    let slots = self.tasks.features.hooks.metadata_slots();
    let path = self.tasks.features.store.metadata_path("s");
    fs::create_dir_all(path.parent().unwrap().join("data")).unwrap();
    fs::write(path, meta.to_json_string(&slots, true)).unwrap();
    let event = json!({"type": "assistant", "timestamp": ago(minutes)});
    self.tasks.features.store.append_chat_event("s", event).await.unwrap();
  }

  fn rollout(&self, minutes: i64) -> PathBuf {
    let usage = json!({"input_tokens": 100, "cached_input_tokens": 0, "output_tokens": 1});
    let rows = [
      json!({"type": "turn_context", "payload": {"model": "gpt-6.3-astra"}}),
      json!({"type": "event_msg", "timestamp": ago(minutes), "payload": {"type": "token_count",
        "info": {"total_token_usage": usage, "last_token_usage": usage}}}),
    ];
    let path = self
      .dir
      .path()
      .join(format!(".codex/sessions/2026/10/18/rollout-2026-10-18T10-00-00-{THREAD_ID}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, rows.map(|row| row.to_string() + "\n").concat()).unwrap();
    path
  }
}

async fn codex_after_restart(backend: &str, minutes: i64, held: bool) -> String {
  let home = CodexHome::new();
  home.session(backend, minutes).await;
  if held {
    home.rollout(minutes);
  }
  ask(&home.tasks).await
}

#[tokio::test]
async fn a_codex_conversation_is_answered_from_its_rollout_which_stays_as_it_was() {
  let home = CodexHome::new();
  home.session("main", 5).await;
  let rollout = home.rollout(5);
  let before = fs::read(&rollout).unwrap();
  // A request that an earlier backend of the session recorded does not describe the thread.
  let tracking: &dyn RunTracking = home.tasks.queue.as_ref();
  tracking.record_request("s", RequestIdentity { account_label: None, model: MODEL.to_string() });

  assert_eq!(ask(&home.tasks).await, "answered");
  assert_eq!(fs::read(&rollout).unwrap(), before);
}

#[tokio::test]
async fn a_codex_question_is_refused_by_the_rules_of_every_backend() {
  assert_eq!(codex_after_restart("other-login", 5, true).await, "account_or_model_changed");
  assert_eq!(codex_after_restart("other-model", 5, true).await, "account_or_model_changed");
  assert_eq!(codex_after_restart("main", 120, true).await, "cache_expired");
  assert_eq!(codex_after_restart("main", 5, false).await, "request_unverified");
}

#[test]
fn the_button_shows_for_the_codex_options() {
  let options = crate::entry::side_question_options(&CodexHome::new().tasks.features).unwrap();
  assert_eq!(options.to_string(), r#"["main", "other-login", "other-model"]"#);
}
