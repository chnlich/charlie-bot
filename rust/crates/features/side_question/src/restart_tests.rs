//! The route after a restart: the queue's record is empty, so the Claude Code transcripts prove the last request.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use charliebot_backends::drivers::{anthropic_compatible, openai_compatible};
use charliebot_services::backend::{CLAUDE_ACCOUNT_FIELD, Env};
use charliebot_services::{RuntimeHooks, test_home};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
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

/// A home, with two listed logins or none, and a `claude` that answers every side question. It holds the `fable`
/// option and one option per endpoint type, named by its type.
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
       api_base: 'http://127.0.0.1:9', context_window: 200000}}\n\
       \x20   - {{id: cc-openai-compatible, label: O, type: cc-openai-compatible, model: {MODEL}, \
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

  /// `answered`, or the reason of the refusal.
  async fn ask(&self) -> String {
    let request = Request::post("/api/sessions/s/side-question")
      .header("content-type", "application/json")
      .body(Body::from(json!({"question": "why?"}).to_string()))
      .unwrap();
    let response = crate::entry::routes(Arc::clone(&self.tasks)).oneshot(request).await.unwrap();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    match body["answer"].as_str() {
      Some(_) => "answered".to_string(),
      None => body["reason"].as_str().unwrap_or_else(|| panic!("{body}")).to_string(),
    }
  }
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
  home.ask().await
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
      assert_eq!(home.ask().await, want, "{backend}: {rows:?}");
    }
  }
}

#[tokio::test]
async fn the_button_shows_for_the_endpoint_options() {
  let home = Home::new(false);
  let ids = crate::entry::side_question_options(&home.tasks.features).unwrap();
  let ids = serde_json::to_value(ids).unwrap();
  assert_eq!(ids, json!(["fable", ENDPOINT_TYPES[0], ENDPOINT_TYPES[1]]));
}
