//! The composed server's sidebar flag for login asks: a session that holds a derived login item reads
//! `has_waiting_items` in every listing shape and in the status poll, with no scan per request. The tests drive the
//! session routes over real `login` watch files, a real host-auth state and a real cron task.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};
use charliebot_services::{FeatureContext, test_home};
use charliebot_store::layout;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus, WatchTarget};
use charliebot_web_reply::login_marks;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

mod support;
use support::fill_late;

const CONFIG: &str = "\
backends:
  options:
    - {id: codex-a, label: Codex A, type: codex, model: m}
  calls:
    new_session: codex-a
host_auth:
  browser_logins:
    - name: alpha
      label: Alpha
      login_command: [/usr/bin/true]
      approval_url_pattern: 'https://\\S+'
      readback_command: [/usr/bin/false]
      input_prompt: Paste the address the browser shows
    - name: hosted
      label: Hosted
      host: synthetic-login-host
      login_command: [/usr/bin/true]
      approval_url_pattern: 'https://\\S+'
      readback_command: [/usr/bin/false]
      input_prompt: Paste the address the browser shows
";

struct Server {
  app: Router,
  home: TempDir,
  features: Arc<FeatureContext>,
}

impl Server {
  fn new() -> Server {
    let home = tempfile::tempdir().expect("a temporary home is available");
    fs::write(home.path().join(CONFIG_FILENAME), CONFIG).expect("the config writes");
    fs::write(
      home.path().join(CREDENTIALS_FILENAME),
      "charliebot:\n  access_key: synthetic-access-key\n",
    )
    .expect("the credentials write");
    let wired = charliebot_wiring::register_all().expect("the server's packages register");
    let features = test_home::features_over(home.path(), Arc::clone(&wired.hooks));
    fill_late(&features, &wired.late);
    let app = features
      .hooks
      .routers()
      .iter()
      .fold(Router::new(), |router, route| router.merge((route.build)(&features)));
    let server = Server { app, home, features };
    server.set_logins("needs_user", None);
    server
  }

  /// Write the host-auth state: the `alpha` login's status, and the `synthetic-login-host` verdict when one is given.
  fn set_logins(&self, alpha: &str, host_status: Option<&str>) {
    let hosts: Vec<Value> = host_status
      .map(|status| {
        json!({
          "alias": "synthetic-login-host", "hostname": "synthetic.example.internal", "status": status,
          "detail": "Synthetic host check", "last_probe_at": "2026-12-10T20:00:00Z",
          "last_change_at": "2026-12-10T20:00:00Z",
        })
      })
      .into_iter()
      .collect();
    let state = json!({"hosts": hosts, "logins": {"alpha": {
      "status": alpha, "detail": "Synthetic readback", "last_check_at": "2026-12-10T20:00:00Z",
    }}});
    fs::write(self.home.path().join("host_auth.json"), state.to_string())
      .expect("the state writes");
  }

  /// An open manager session with an empty log.
  fn add_session(&self, id: &str) {
    let mut meta = SessionMetadata::new(id, id, TaskProfile::Manager);
    meta.starred = true;
    let directory = self.features.store.session_dir(id);
    fs::create_dir_all(directory.join("data")).expect("the session data directory is created");
    fs::write(
      directory.join("metadata.json"),
      meta.to_json_string(&self.features.hooks.metadata_slots(), true),
    )
    .expect("the metadata writes");
    fs::write(directory.join("data").join("chat_events.jsonl"), "").expect("the log writes");
    self.features.store.invalidate_cache(id);
  }

  fn watch_path(&self, session_id: &str) -> PathBuf {
    layout::triggers_dir(&self.features.store.session_dir(session_id))
      .join(format!("watch-{session_id}.json"))
  }

  /// Write the pending `login:alpha` watch of `session_id`, registered at `minute` past a fixed hour.
  fn watch(&self, session_id: &str, minute: u32) {
    let at = |text: &str| UtcDateTime::parse(text).expect("the fixture time parses");
    let trigger = PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id: format!("watch-{session_id}"),
      session_id: session_id.to_string(),
      fire_at: at("2100-01-01T00:00:00Z"),
      message: "synthetic wake".to_string(),
      created_at: at(&format!("2026-12-04T09:{minute:02}:00Z")),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: vec![WatchTarget::Login { name: "alpha".to_string() }],
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    let path = self.watch_path(session_id);
    fs::create_dir_all(path.parent().expect("a triggers directory")).expect("the directory");
    fs::write(path, serde_json::to_string(&trigger).expect("the trigger serializes"))
      .expect("the watch writes");
  }

  async fn refresh(&self) {
    login_marks::refresh(&self.features).await;
  }

  async fn get(&self, uri: &str) -> Value {
    let request = Request::builder().uri(uri).body(Body::empty()).expect("the request builds");
    let response = self.app.clone().oneshot(request).await.expect("the router is infallible");
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    serde_json::from_slice(&bytes).expect("the body is JSON")
  }

  /// The session's flag in each listing shape and in the status poll, which must all agree.
  async fn flag(&self, id: &str) -> bool {
    let uris = [
      "/api/sessions/".to_string(),
      "/api/sessions/?compact=1".to_string(),
      "/api/sessions/?compact=move".to_string(),
      format!("/api/sessions/?ids={id}"),
      "/api/sessions/starred".to_string(),
      format!("/api/sessions/starred?ids={id}"),
      format!("/api/sessions/search?q={id}"),
      format!("/api/sessions/status?ids={id}"),
      "/api/sessions/status?filter=all".to_string(),
    ];
    let mut flags = Vec::new();
    for uri in uris {
      let body = self.get(&uri).await;
      let flag = waiting_flag(&body, id).unwrap_or_else(|| panic!("{uri} has no row: {body}"));
      flags.push((uri, flag));
    }
    let first = flags[0].1;
    assert!(flags.iter().all(|(_, flag)| *flag == first), "the shapes disagree: {flags:?}");
    first
  }
}

/// The flag of the row of `id` in any listing shape: a row array, a column object, a `sessions` wrapper or the status
/// poll's `rows` map.
fn waiting_flag(body: &Value, id: &str) -> Option<bool> {
  if let Some(rows) = body.get("rows") {
    return rows.get(id)?.get("has_waiting_items")?.as_bool();
  }
  if let Some(sessions) = body.get("sessions") {
    return waiting_flag(sessions, id);
  }
  match body.as_array() {
    Some(rows) => rows.iter().find(|row| row["id"] == id)?.get("has_waiting_items")?.as_bool(),
    None => {
      // The column form writes an id that is no UUID with a `~` mark.
      let cells = body["id"].as_array()?;
      let index = cells
        .iter()
        .position(|cell| cell.as_str().map(|c| c.trim_start_matches('~')) == Some(id))?;
      body["has_waiting_items"][index].as_bool()
    }
  }
}

#[tokio::test]
async fn the_holder_of_a_login_watch_is_flagged_until_the_ask_ends_and_no_request_scans() {
  let server = Server::new();
  for id in ["login-first", "login-second"] {
    server.add_session(id);
  }
  assert!(!server.flag("login-first").await);
  server.watch("login-first", 0);
  server.watch("login-second", 10);
  server.refresh().await;
  assert!(server.flag("login-first").await, "the first watcher holds the ask");
  assert!(!server.flag("login-second").await, "a second waiting session gets no mark");

  // The flag comes from memory: with the watch files gone, requests between refreshes answer as before.
  fs::remove_file(server.watch_path("login-first")).expect("the watch file goes");
  fs::remove_file(server.watch_path("login-second")).expect("the watch file goes");
  assert!(server.flag("login-first").await);
  assert!(server.flag("login-first").await);

  // A refresh that fails keeps the holders.
  fs::write(server.home.path().join("host_auth.json"), "{broken").expect("the state breaks");
  server.refresh().await;
  assert!(server.flag("login-first").await);
  server.set_logins("needs_user", None);

  // The watches ended.
  server.refresh().await;
  assert!(!server.flag("login-first").await);

  server.watch("login-first", 0);
  server.watch("login-second", 10);
  server.refresh().await;
  assert!(server.flag("login-first").await);
  server.set_logins("ok", None);
  server.refresh().await;
  assert!(!server.flag("login-first").await, "a login that reads ok asks nothing");
  assert!(!server.flag("login-second").await);

  // The holder closes: the next watcher holds.
  server.set_logins("needs_user", None);
  server.refresh().await;
  let closed =
    json!({"id": "close", "type": "task_closed", "request_id": "close", "outcome": "completed"});
  server.features.store.append_chat_event("login-first", closed).await.expect("the session closes");
  server.refresh().await;
  // A closed session leaves the listings, and the status poll still answers a request that names it.
  let poll = server.get("/api/sessions/status?ids=login-first").await;
  assert_ne!(waiting_flag(&poll, "login-first"), Some(true), "{poll}");
  assert!(server.flag("login-second").await, "the next watcher takes the ask over");
}

#[tokio::test]
async fn a_status_view_read_brings_the_flag_to_what_the_view_shows() {
  let server = Server::new();
  server.add_session("view-holder");
  server.watch("view-holder", 0);
  let status = server.get("/api/internal/web/status?session_id=view-holder").await;
  assert_eq!(status["login_waiting"][0]["login"], json!("alpha"), "{status}");
  assert!(server.flag("view-holder").await);
}

#[tokio::test]
async fn a_cron_host_gate_item_flags_its_holder() {
  let server = Server::new();
  server.add_session("cron-holder");
  let home = server.home.path();
  let prompt = home.join("round-prompt.md");
  fs::write(&prompt, "Run the synthetic round.\n").expect("the prompt writes");
  let task = home.join("config.d/cron.d/round.yaml");
  fs::create_dir_all(task.parent().expect("a cron directory")).expect("the cron directory");
  fs::write(
    task,
    format!(
      "cron: '0 3 * * *'\nmode: worker\nenabled: true\ntimezone: UTC\nsession_id: cron-holder\n\
       improve_host: synthetic-login-host\nprompt_file: {}\n",
      prompt.display()
    ),
  )
  .expect("the task writes");
  server.refresh().await;
  assert!(!server.flag("cron-holder").await, "no host has answered");
  server.set_logins("ok", Some("needs-interactive-auth"));
  server.refresh().await;
  assert!(server.flag("cron-holder").await);
  server.set_logins("ok", Some("ok"));
  server.refresh().await;
  assert!(!server.flag("cron-holder").await);
}
