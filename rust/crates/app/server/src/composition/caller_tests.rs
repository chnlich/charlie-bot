//! What each sender may do over the composed router: the user, a process of a session that sends the access key, a run
//! with its token, and the token of a run that ended.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::event_types;
use charliebot_core::run_token::{CALLER_SESSION_HEADER, RunTokenClaims, sign_run_token};
use charliebot_services::FeatureContext;
use charliebot_store::control_events::{self, ACTOR_AGENT, ACTOR_SYSTEM, ACTOR_USER};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{CreateTask, RunOutcome, RunOutcomeKind, TaskCaller};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use super::{ComposedApp, PAGE_STATE, composed_app};

const KEY: &str = "synthetic-access-key";

/// One header that says who sends a request.
type SenderHeader = (&'static str, String);

/// A step that the server keeps for the user: its request, and the status that the user's own request gets.
type Step = (Method, String, Value, StatusCode);

fn bearer(credential: &str) -> SenderHeader {
  ("authorization", format!("Bearer {credential}"))
}

/// The user: the access key alone, as the browser and a command outside every session send it.
fn the_user() -> Vec<SenderHeader> {
  vec![bearer(KEY)]
}

/// A process of `session_id` that sends the access key, as a command that lost its run token does.
fn a_process_of(session_id: &str) -> Vec<SenderHeader> {
  let mut sender = the_user();
  sender.push((CALLER_SESSION_HEADER, session_id.to_string()));
  sender
}

struct Server {
  home: TempDir,
  app: ComposedApp,
}

impl Server {
  fn new() -> Self {
    let home = tempfile::tempdir().expect("a temporary home");
    let write = |name: &str, text: String| {
      std::fs::write(home.path().join(name), text).expect("the home file writes");
    };
    write("credentials.yaml", format!("charliebot:\n  access_key: {KEY}\n"));
    write(
      "config.yaml",
      "paths:\n  workspace_dirs: []\nbackends:\n  options:\n    - {id: synthetic-claude, label: Synthetic, type: cc-claude, model: claude-opus-5}\n  calls:\n    new_session: synthetic-claude\n".to_string(),
    );
    let app = composed_app(home.path());
    Self { home, app }
  }

  fn features(&self) -> &Arc<FeatureContext> {
    &self.app.1
  }

  /// A manager session on a backend that the config does not list, so no message to it starts a process.
  async fn session(&self, name: &str) -> String {
    let create = CreateTask {
      request_id: format!("synthetic-{name}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(name.to_string()),
      backend: Some("synthetic".to_string()),
      group: None,
      session_id: None,
    };
    let created = self.features().store.create_task(create, TaskCaller::System, Map::new()).await;
    created.expect("a synthetic session").id
  }

  /// Records `run_id` as a launched run of the session, and returns the sender that has the run's token.
  fn launch(&self, session_id: &str, run_id: &str) -> Vec<SenderHeader> {
    let run_path = self.features().store.run_metadata_path(session_id, run_id);
    std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("the run directory");
    let record = json!({
      "id": run_id, "session_id": session_id, "kind": "manager_turn", "pid": 424242, "pid_start": "1",
    });
    std::fs::write(&run_path, record.to_string()).expect("the launched run record");
    assert_eq!(self.features().store.run_identity_refusal(session_id, run_id).unwrap(), None);
    let claims = RunTokenClaims {
      session_id: session_id.to_string(),
      run_id: run_id.to_string(),
      agent: "synthetic".into(),
    };
    vec![bearer(&sign_run_token(&claims, KEY).expect("sign the run token"))]
  }

  async fn finish(&self, session_id: &str, run_id: &str) {
    let store = &self.features().store;
    let guard = store.control_lock().await;
    store
      .record_finish_locked(&guard, session_id, run_id, RunOutcome::new(RunOutcomeKind::Success))
      .await
      .expect("finish the launched run");
    assert!(store.read_run_sync(session_id, run_id).unwrap().unwrap().ended_at.is_some());
  }

  /// The answer to one request, with a body that is not JSON read as null.
  async fn send(
    &self,
    sender: &[SenderHeader],
    method: &Method,
    path: &str,
    body: &Value,
  ) -> (StatusCode, Value) {
    let mut request = Request::builder()
      .method(method)
      .uri(path)
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(body.to_string()))
      .expect("build the request");
    for (name, value) in sender {
      request.headers_mut().insert(*name, value.parse().expect("a header value"));
    }
    let response = self.app.0.clone().oneshot(request).await.expect("the route answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("read the answer");
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
  }

  /// Sends the steps as a process of `caller` with the access key and as its run `run`. Both get 403 on each one and
  /// leave every file as it was. Then the user's own requests take the steps in order.
  async fn only_the_user_takes(&self, caller: &str, run: &[SenderHeader], steps: &[Step]) {
    let process = a_process_of(caller);
    let mut wrong = Vec::new();
    let before = self.files();
    for (method, path, body, _) in steps {
      for (name, sender) in [("a process of a session", process.as_slice()), ("a run", run)] {
        let (status, _) = self.send(sender, method, path, body).await;
        if status != StatusCode::FORBIDDEN {
          wrong.push(format!("{method} {path} answers {name} {status}"));
        }
      }
    }
    if self.files() != before {
      wrong.push("a refused request changed the home".to_string());
    }
    for (method, path, body, for_the_user) in steps {
      let (status, answer) = self.send(&the_user(), method, path, body).await;
      if status != *for_the_user {
        wrong.push(format!("{method} {path} answers the user {status}: {answer}"));
      }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
  }

  /// Every file of the home with its bytes, so a test sees any write of a refused request.
  fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
      for entry in std::fs::read_dir(dir).expect("the directory reads") {
        let path = entry.expect("the entry reads").path();
        if path.is_dir() {
          collect(&path, files);
        } else {
          let bytes = std::fs::read(&path).expect("the file reads");
          files.insert(path, bytes);
        }
      }
    }
    let mut files = BTreeMap::new();
    collect(self.home.path(), &mut files);
    files
  }
}

/// The access key names no run. With it, a chat message from a session would be the user's own words, and a close of the
/// caller's own session would not wait for the end of a run or for the user.
#[tokio::test]
async fn a_process_with_the_access_key_writes_no_words_of_the_user_and_does_not_close_its_own_session()
 {
  let _page_state = PAGE_STATE.read().await;
  let server = Server::new();
  let caller = server.session("caller").await;
  let run = server.launch(&caller, "caller-run");
  let busy = server.session("busy").await;
  server.launch(&busy, "busy-run");

  let message_path = format!("/api/chat/{busy}/message");
  let message = |id: &str| json!({"content": "synthetic words", "request_id": id});
  let before = server.files();
  for (path, body) in [
    (message_path.clone(), message("process")),
    (format!("/api/sessions/{caller}/archive"), json!({"request_id": "own"})),
  ] {
    let (status, _) = server.send(&a_process_of(&caller), &Method::POST, &path, &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
  }
  assert!(server.files() == before, "a refused request changed the home");

  for (sender, id, actor) in [(run, "run", ACTOR_AGENT), (the_user(), "user", ACTOR_USER)] {
    let (status, answer) = server.send(&sender, &Method::POST, &message_path, &message(id)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let events = server.features().store.load_chat_events_sync(&busy).expect("the events load");
    let stored =
      events.iter().find(|event| event["id"].as_str() == answer["input_event_id"].as_str());
    assert_eq!(stored.expect("the message is stored")["actor"].as_str(), Some(actor));
  }
}

/// The user's steps that change a session, in an order that lets each one take effect.
#[tokio::test]
async fn a_change_that_is_the_users_refuses_a_session_with_the_access_key_and_with_its_run_token() {
  let _page_state = PAGE_STATE.read().await;
  let server = Server::new();
  let caller = server.session("caller").await;
  let run = server.launch(&caller, "caller-run");
  let target = server.session("target").await;
  server.launch(&target, "target-run");
  server.finish(&target, "target-run").await;
  let spare = server.session("spare").await;
  let busy = server.session("busy").await;
  server.launch(&busy, "busy-run");
  let words = json!({"content": "synthetic words", "request_id": "words"});
  let message_path = format!("/api/chat/{busy}/message");
  let (_, sent) = server.send(&the_user(), &Method::POST, &message_path, &words).await;

  let ok = StatusCode::OK;
  let session = |id: &str, step: &str| format!("/api/sessions/{id}/{step}");
  let request = |id: &str| json!({"request_id": id});
  let acknowledge = json!({"request_id": "ack", "input_ids": [sent["input_event_id"]]});
  let rename = json!({"name": "renamed", "node_prompt": "a rule"});
  let steps = [
    (Method::POST, "/api/sessions/".to_string(), json!({"name": "opened"}), ok),
    (Method::PATCH, format!("/api/sessions/{target}"), rename, ok),
    (Method::POST, session(&target, "read"), json!({}), ok),
    (Method::POST, session(&target, "view"), json!({}), ok),
    (Method::POST, session(&target, "rounds/r1/rate"), json!({"rating": "thumbs_up"}), ok),
    (Method::POST, session(&target, "runs/target-run/cancel"), request("stop"), ok),
    (Method::POST, session(&target, "archive"), request("close"), ok),
    (Method::POST, session(&target, "unarchive"), json!({}), ok),
    (Method::POST, session(&busy, "task-inputs/acknowledge"), acknowledge, ok),
    (Method::DELETE, session(&spare, "permanent"), json!({}), StatusCode::NO_CONTENT),
  ];
  server.only_the_user_takes(&caller, &run, &steps).await;
}

/// The user's steps whose requests here name a record that does not exist or have an unusable body, so the user's own
/// request passes the caller check and stops there.
#[tokio::test]
async fn a_decision_that_is_the_users_refuses_a_session_with_the_access_key_and_with_its_run_token()
{
  let _page_state = PAGE_STATE.read().await;
  let server = Server::new();
  let caller = server.session("caller").await;
  let run = server.launch(&caller, "caller-run");
  let list = format!("/api/slack-auto-reply/sessions/{caller}");
  let sudo = "/api/host-auth/sudo-requests/no-request";
  let retry = json!({"request_id": "again", "run_id": "no-run"});
  let approval = json!({"password": "synthetic", "expected_sha256": "0"});
  let (missing, unusable) = (StatusCode::NOT_FOUND, StatusCode::UNPROCESSABLE_ENTITY);
  let steps = [
    (Method::POST, format!("/api/sessions/{caller}/retry"), retry, missing),
    (Method::GET, "/slack-auto-reply?session=no-session".to_string(), json!({}), missing),
    (Method::POST, format!("{list}/seen"), json!({"channel": "C0SYNTHETIC", "ts": "1"}), missing),
    (Method::POST, format!("{list}/rules"), json!({"sentence": " "}), unusable),
    (Method::POST, "/api/slack-auto-reply/rules/remove".to_string(), json!({}), unusable),
    (Method::POST, format!("{sudo}/approve"), approval, missing),
    (Method::POST, format!("{sudo}/reject"), json!({}), missing),
  ];
  server.only_the_user_takes(&caller, &run, &steps).await;
}

/// A session that asks to close itself while it holds unread news waits for the user's read, so only the user's own
/// read completes the close.
#[tokio::test]
async fn a_close_that_waits_for_the_user_waits_until_the_user_reads() {
  let _page_state = PAGE_STATE.read().await;
  let server = Server::new();
  let store = &server.features().store;
  let waiting = server.session("waiting").await;
  let other = server.session("other").await;
  let run = server.launch(&other, "other-run");
  server.launch(&waiting, "owner-run");
  let close = control_events::build_control_event(
    event_types::TASK_CLOSE_REQUESTED,
    ACTOR_SYSTEM,
    &waiting,
    Some(&control_events::stable_close_request_event_id(&waiting, "close")),
    None,
    [
      (event_types::REQUEST_ID.to_string(), json!("close")),
      (event_types::OWNER_RUN_ID.to_string(), json!("owner-run")),
      ("summary".to_string(), json!("delivered")),
      (event_types::RESULT_REFS.to_string(), json!(["report:page"])),
      (event_types::RUN_IDS.to_string(), json!([])),
    ],
  );
  {
    let guard = store.control_lock().await;
    store.append_control_fact(&guard, &waiting, close).await.expect("the close request stores");
  }
  server.finish(&waiting, "owner-run").await;
  store.mark_unread(&waiting).await.expect("the session turns unread");

  let read = format!("/api/sessions/{waiting}/read");
  for sender in [run, a_process_of(&other), a_process_of(&waiting)] {
    let (status, _) = server.send(&sender, &Method::POST, &read, &json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{sender:?}");
    let meta = store.read_metadata_fresh(&waiting).unwrap().expect("the session exists");
    assert!(meta.has_unread, "{sender:?}");
    assert_eq!(store.task_state(&waiting).unwrap(), "open", "{sender:?}");
  }

  let (status, _) = server.send(&the_user(), &Method::POST, &read, &json!({})).await;
  assert_eq!(status, StatusCode::OK);
  assert!(!store.read_metadata_fresh(&waiting).unwrap().expect("the session exists").has_unread);
  assert_eq!(store.task_state(&waiting).unwrap(), "archived");
}

#[tokio::test]
async fn ended_run_token_reads_session_detail_but_changes_nothing() {
  let _page_state = PAGE_STATE.read().await;
  let server = Server::new();
  let session = server.session("synthetic-session").await;
  let run = server.launch(&session, "synthetic-run");
  let path = format!("/api/sessions/{session}");
  // `charliebot session create --group` files the new session from inside a live run.
  let (group, joins) = (format!("{path}/group"), json!({"group": "synthetic group"}));
  let (status, _) = server.send(&run, &Method::POST, &group, &joins).await;
  assert_eq!(status, StatusCode::OK);
  server.finish(&session, "synthetic-run").await;

  // The reviewer reads task_state after the invoking run has ended to check cancellation.
  let (status, body) = server.send(&run, &Method::GET, &path, &json!({})).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(body.get("task_state").and_then(Value::as_str), Some("open"));

  let before = server.files();
  for (method, path, body) in [
    (Method::PATCH, path.clone(), json!({"task_parent_id": null})),
    (Method::POST, format!("{path}/backend"), json!({"backend": "synthetic-claude"})),
    (Method::POST, format!("{path}/read"), json!({})),
    (Method::POST, format!("{path}/view"), json!({})),
    (Method::POST, format!("{path}/star"), json!({})),
    (Method::POST, format!("{path}/unstar"), json!({})),
    (Method::POST, group, json!({"group": null})),
    (Method::POST, format!("{path}/rounds/r1/rate"), json!({"rating": "thumbs_up"})),
    (
      Method::POST,
      "/api/sessions/groups/rename".to_string(),
      json!({"old_name": "synthetic group", "new_name": "other group"}),
    ),
    (Method::POST, "/api/sessions/groups/delete".to_string(), json!({"group": "synthetic group"})),
    (Method::DELETE, format!("{path}/permanent"), json!({})),
  ] {
    let (status, _) = server.send(&run, &method, &path, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
  }
  assert!(server.files() == before, "an ended run's token changed the home");
}
