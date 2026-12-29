//! `github draft --asked-by` of a verdict, end to end: the command in a child test process with a scripted reader, the
//! draft routes of a loopback server, and a stub of the GitHub API that records every call.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::{Json, Router};
use charliebot_agents::cli_host::LazyHost;
use charliebot_agents::test_scripted::{
  Responder, ScriptRecord, TOOL_LESS_TYPE, register_scripted_types, scripted_config,
};
use charliebot_core::config::CallClass;
use charliebot_core::event_types;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::test_home::features_with_config;
use charliebot_services::{FeatureContext, Late, RuntimeHooks};
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_USER, build_control_event};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::test_support::task_runtime_over;
use serde_json::{Deserializer, Map, Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;

use crate::{cli, draft, listen};

const HOME_ENV: &str = "CHARLIEBOT_HOME";
const ARGS_ENV: &str = "VERDICT_TEST_ARGS";
const PROMPT_FILE: &str = "prompt.txt";
const KEY: &str = "synthetic-access-key";
const TOKEN: &str = "synthetic-github-token";
const READER: &str = "reader";

/// The commit that the card names, and a later head.
const READ: &str = "f7bb785ac7f6a4fbd85db831e6ddd0e544ce427c";
const PUSHED: &str = "ba6c05032979fbcaeed8193f4af44a4d9a819884";
/// The time of the operator's words, and commit dates on each side of it.
const SAID_AT: &str = "2099-01-01T03:58:09Z";
const BEFORE: &str = "2099-01-01T03:58:08Z";

const APPROVES: &str =
  "(2) none\n(6) none\n(8) They approve it.\nVERDICT: acme/widget#12 approve\nPASS";

/// The command under test. It does nothing unless a case spawned it.
#[test]
fn verdict_command_child() {
  let Ok(args) = std::env::var(ARGS_ENV) else { return };
  let args: Vec<OsString> = args.split(' ').map(OsString::from).collect();
  if let Err(error) =
    cli::main(&args, &LazyHost::new(|| anyhow::bail!("only the server reads verdicts")))
  {
    eprintln!("{}", error.body);
    std::process::exit(error.code);
  }
}

/// What the stub GitHub API answers and what it saw.
struct Github {
  head: &'static str,
  /// The committer date of the card's commit; `None` answers 500.
  commit_date: Option<&'static str>,
  /// Each call as its method, path, authorization and body.
  calls: Vec<(Method, String, String, Value)>,
}

struct Harness {
  answer: Arc<Mutex<Option<String>>>,
  home: TempDir,
  features: Arc<FeatureContext>,
  github: Arc<Mutex<Github>>,
  session: String,
}

/// One run of the command: its exit code, its readback and its error output.
struct Ran {
  code: i32,
  readback: Value,
  stderr: String,
}

async fn serve(router: Router) -> u16 {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();
  tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
  port
}

fn stub(github: &Arc<Mutex<Github>>) -> Router {
  let github = Arc::clone(github);
  Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
    let github = Arc::clone(&github);
    async move {
      let mut github = github.lock().unwrap();
      let path = uri.path().to_string();
      let authorization = headers[header::AUTHORIZATION].to_str().unwrap().to_string();
      let body = serde_json::from_str(&body).unwrap_or(Value::Null);
      github.calls.push((method.clone(), path.clone(), authorization, body));
      if method == Method::POST {
        let sent = json!({"html_url": "https://github.example/review", "user": {"login": "op"}});
        (StatusCode::OK, Json(sent))
      } else if path.contains("/git/commits/") {
        match github.commit_date {
          Some(date) => (StatusCode::OK, Json(json!({"committer": {"date": date}}))),
          None => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"message": "down"}))),
        }
      } else {
        (StatusCode::OK, Json(json!({"state": "open", "head": {"sha": github.head}})))
      }
    }
  })
}

impl Harness {
  async fn start() -> Self {
    charliebot_cli_common::http::ensure_crypto_provider();
    let calls = Vec::new();
    let github = Arc::new(Mutex::new(Github { head: READ, commit_date: Some(BEFORE), calls }));
    let api = format!("http://127.0.0.1:{}/", serve(stub(&github)).await);

    let home = tempfile::tempdir().unwrap();
    let token = home.path().join("print-token");
    charliebot_shell_harness::write_executable(&token, format!("#!/bin/sh\necho {TOKEN}\n"));
    let write = |name: &str, text: String| std::fs::write(home.path().join(name), text).unwrap();
    let config = |port: u16| {
      format!(
        "server:\n  port: {port}\ngithub:\n  user_token_command: {}\nbackends:\n  options:\n    - {{id: {READER}, \
         label: R, type: {TOOL_LESS_TYPE}, model: scripted}}\n",
        token.display()
      )
    };
    write("config.yaml", config(1));
    write("credentials.yaml", format!("charliebot:\n  access_key: {KEY}\n"));
    let mut hooks = RuntimeHooks::new();
    hooks.install_package("features.taste", charliebot_taste::register).unwrap();
    let late = Late::new();
    hooks
      .install_package("features.drafts", |hooks| charliebot_drafts::register(hooks, &late))
      .unwrap();
    let answer = Arc::new(Mutex::new(None::<String>));
    let reply = Arc::clone(&answer);
    let prompt_file = home.path().join(PROMPT_FILE);
    let responder: Arc<Responder> = Arc::new(move |call| {
      std::fs::write(&prompt_file, &call.prompt)?;
      reply.lock().unwrap().clone().ok_or_else(|| anyhow::anyhow!("the synthetic reader is down"))
    });
    register_scripted_types(&mut hooks, responder, Arc::new(ScriptRecord::default())).unwrap();
    hooks.draft_platform(listen::NAME, draft::platform_factory_over(api)).unwrap();
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root");
    let mut cfg = scripted_config(
      home.path(),
      &[(READER, TOOL_LESS_TYPE)],
      &[],
      &[(CallClass::ColdRead, READER)],
    );
    cfg.github = hooks.load_config(home.path()).unwrap().github.clone();
    let features =
      features_with_config(home.path(), checkout, Default::default(), cfg, Arc::new(hooks));
    late.set(task_runtime_over(Arc::clone(&features)));
    let routes = Router::new();
    let routers = features.hooks.routers();
    let router = routers.iter().fold(routes, |all, route| all.merge((route.build)(&features)));
    write("config.yaml", config(serve(router).await));

    let task = CreateTask {
      request_id: "verdict".to_string(),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some("verdict".to_string()),
      backend: Some(READER.to_string()),
      group: None,
      session_id: None,
    };
    let session =
      features.store.create_task(task, TaskCaller::System, Map::new()).await.unwrap().id;
    Harness { answer, home, features, github, session }
  }

  /// Appends one event of the time [`SAID_AT`] and returns its number.
  async fn append(&self, kind: &str, actor: &str, source: &str, fields: Value) -> u64 {
    let number = self.features.store.load_chat_events_sync(&self.session).unwrap().len();
    let at = Some(UtcDateTime::parse(SAID_AT).unwrap());
    let fields = fields.as_object().unwrap().clone();
    let event = build_control_event(kind, actor, source, None, at, fields);
    self.features.store.append_chat_event(&self.session, event).await.unwrap();
    number as u64
  }

  async fn typed(&self, words: &str) -> u64 {
    let words = json!({"content": words});
    self.append(event_types::USER, ACTOR_USER, &self.session, words).await
  }

  /// Runs `github draft` of `review` on the card's commit, with the operator's words in `event`. `answer` is the
  /// reader's; `None` leaves the reader down.
  async fn draft(&self, review: &str, text: &str, event: u64, answer: Option<&str>) -> Ran {
    let mut args = format!(
      "draft --repo acme/widget --number 12 --review {review} --commit {READ} --asked-by {event}"
    );
    if !text.is_empty() {
      let body = self.home.path().join("body.txt");
      std::fs::write(&body, text).unwrap();
      args.push_str(&format!(" --file {}", body.display()));
    }
    self.run(&args, answer).await
  }

  async fn run(&self, args: &str, answer: Option<&str>) -> Ran {
    *self.answer.lock().unwrap() = answer.map(str::to_string);
    let module = module_path!().split_once("::").unwrap().1;
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
      .args(["--exact", &format!("{module}::verdict_command_child"), "--nocapture"])
      .env_clear()
      .env(HOME_ENV, self.home.path())
      .env("HOME", self.home.path())
      .env(SESSION_ID_ENV, &self.session)
      .env(ARGS_ENV, args);
    let output = tokio::task::spawn_blocking(move || command.output().unwrap()).await.unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The test harness writes around the command's output, so the readback is the first JSON value from its brace.
    let readback = stdout
      .find('{')
      .and_then(|start| Deserializer::from_str(&stdout[start..]).into_iter::<Value>().next()?.ok());
    Ran {
      code: output.status.code().expect("the child was not killed"),
      readback: readback.unwrap_or(Value::Null),
      stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
  }

  /// The posted reviews: each one's path, authorization and body.
  fn posts(&self) -> Vec<(String, String, Value)> {
    let github = self.github.lock().unwrap();
    let posts = github.calls.iter().filter(|call| call.0 == Method::POST);
    posts.map(|(_, path, token, body)| (path.clone(), token.clone(), body.clone())).collect()
  }

  fn logged(&self, kind: &str) -> usize {
    let events = self.features.store.load_chat_events_sync(&self.session).unwrap();
    events.iter().filter(|event| event.to_value()["type"] == kind).count()
  }

  fn assert_posted_once(&self, body: Value) {
    let path = "/repos/acme/widget/pulls/12/reviews".to_string();
    assert_eq!(self.posts(), [(path, format!("Bearer {TOKEN}"), body)]);
  }

  /// The card of `ran` waits with a reason that holds `reason`, and nothing is posted.
  fn assert_waits(&self, ran: &Ran, reason: &str) {
    assert_eq!(ran.code, 0, "{reason}: {}", ran.stderr);
    assert_eq!(ran.readback["outcome"], "held", "{reason}: {}", ran.readback);
    let printed = ran.readback["reason"].as_str().unwrap();
    assert!(printed.contains(reason), "{reason}: {printed}");
    assert_eq!(self.posts(), [], "{reason}");
  }
}

/// The recorded case of a typed reply in a chat thread, with made-up words and names.
#[tokio::test]
#[ignore = "integration"]
async fn an_approval_that_the_operator_typed_in_a_thread_is_posted_once() {
  let harness = Harness::start().await;
  let link = json!({"content": "Please look at https://github.com/acme/widget/pull/12"});
  harness.append(event_types::AGENT_MESSAGE, ACTOR_AGENT, &harness.session, link).await;
  let words = json!({"content": "fine, approve it, no text", "slack": {"sender_role": "operator"}});
  let event =
    harness.append(event_types::AGENT_MESSAGE, ACTOR_AGENT, &harness.session, words).await;

  let ran = harness.draft("approve", "", event, Some(APPROVES)).await;

  assert_eq!(ran.code, 0, "{}", ran.stderr);
  assert_eq!(ran.readback["outcome"], "sent", "{}", ran.readback);
  harness.assert_posted_once(json!({"event": "APPROVE", "commit_id": READ}));
  // The reader gets the words and not the card.
  let prompt = std::fs::read_to_string(harness.home.path().join(PROMPT_FILE)).unwrap();
  assert!(prompt.starts_with("(no text)"), "{prompt}");
  let block: Value = serde_json::from_str(prompt.rsplit_once("\nREQUEST\n").unwrap().1).unwrap();
  assert_eq!(block.as_object().unwrap().keys().collect::<Vec<_>>(), ["messages"]);
  assert_eq!(block["messages"].as_array().unwrap().len(), 2, "{block}");
  assert!(!prompt.contains(&READ[..8]), "{prompt}");

  // The same verdict on the same commit goes out once, with any text and any letter case of the repository.
  let again = harness.draft("approve", "", event, Some(APPROVES)).await;
  let with_text = harness.draft("approve", "Looks good.", event, Some(APPROVES)).await;
  let cased = format!(
    "draft --repo Acme/Widget --number 12 --review approve --commit {READ} --asked-by {event}"
  );
  let cased = harness.run(&cased, Some(APPROVES)).await;
  for held in [again, with_text, cased] {
    assert_eq!(held.readback["outcome"], "held", "{} {}", held.readback, held.stderr);
    assert!(held.readback["reason"].as_str().unwrap().contains("already sent"));
  }
  assert_eq!(harness.posts().len(), 1);
}

/// The recorded case of an option picked on a review page, with made-up words and names.
#[tokio::test]
#[ignore = "integration"]
async fn an_approval_with_a_text_that_the_operator_picked_on_a_page_is_posted_once() {
  let harness = Harness::start().await;
  let page = harness.home.path().join("review.html");
  std::fs::write(&page, "<p>acme/widget#12: approve with this comment? Rename the flag.</p>")
    .unwrap();
  let words = format!(
    "[Artifact comments · /absolute_filepath{}] (1)\n\n1. ▸ Q1\n   ↳ approve with the comment",
    page.display()
  );
  let event = harness.typed(&words).await;

  let ran = harness.draft("approve", "Rename the flag.", event, Some(APPROVES)).await;

  assert_eq!(ran.readback["outcome"], "sent", "{} {}", ran.readback, ran.stderr);
  let review = json!({"event": "APPROVE", "commit_id": READ, "body": "Rename the flag."});
  harness.assert_posted_once(review);
  let prompt = std::fs::read_to_string(harness.home.path().join(PROMPT_FILE)).unwrap();
  let block: Value = serde_json::from_str(prompt.rsplit_once("\nREQUEST\n").unwrap().1).unwrap();
  assert_eq!(block["messages"].as_array().unwrap().len(), 2, "{block}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_verdict_waits_when_the_answer_does_not_give_it() {
  let harness = Harness::start().await;
  let event = harness.typed("approve it").await;
  for (answer, reason) in [
    ("They ask for changes.\nVERDICT: acme/widget#12 request changes\nPASS", "another verdict"),
    ("VERDICT: acme/widget#13 approve\nPASS", "another pull request"),
    ("VERDICT: acme/gadget#12 approve\nPASS", "another pull request"),
    ("VERDICT: acme/widget#12@ba6c0503 approve\nPASS", "for commit f7bb785a"),
    ("VERDICT: none\nPASS", "names no verdict"),
    ("They approve it.\nPASS", "no VERDICT: line"),
    ("They approve it.\nVERDICT: acme/widget#12 approve", "does not pass"),
  ] {
    let answer = format!("(2) none\n(6) none\n(8) {answer}");
    harness.assert_waits(&harness.draft("approve", "", event, Some(&answer)).await, reason);
  }
  harness.assert_waits(&harness.draft("approve", "", event, None).await, "could not run");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_verdict_waits_unless_its_commit_is_older_than_the_words_and_still_the_head() {
  let harness = Harness::start().await;
  let event = harness.typed("approve it").await;
  for (date, reason) in [
    (Some(SAID_AT), "not older than the operator's words"),
    (Some("2099-01-01T05:58:10+02:00"), "not older than the operator's words"),
    (Some("yesterday"), "cannot be read"),
    (None, "cannot be read"),
  ] {
    harness.github.lock().unwrap().commit_date = date;
    harness.assert_waits(&harness.draft("approve", "", event, Some(APPROVES)).await, reason);
  }

  *harness.github.lock().unwrap() =
    Github { head: PUSHED, commit_date: Some(BEFORE), calls: vec![] };
  let ran = harness.draft("approve", "", event, Some(APPROVES)).await;
  assert_ne!(ran.code, 0);
  assert!(ran.stderr.contains("head is now ba6c0503"), "{}", ran.stderr);
  assert_eq!(harness.posts(), []);
}

#[tokio::test]
#[ignore = "integration"]
async fn an_event_that_is_not_the_operators_own_message_registers_nothing() {
  let harness = Harness::start().await;
  let own = harness.session.clone();
  let words = "approve it";
  let someone = json!({"content": words, "slack": {"sender_role": "other"}});
  let speech = json!({"content": words, "input_mode": "talk"});
  let typed = json!({"content": words});
  for event in [
    harness.append(event_types::AGENT_MESSAGE, ACTOR_AGENT, &own, someone).await,
    harness.append(event_types::AGENT_MESSAGE, ACTOR_AGENT, &own, typed.clone()).await,
    harness.append(event_types::USER, ACTOR_USER, &own, speech).await,
    harness.append(event_types::USER, ACTOR_USER, "another-session", typed).await,
  ] {
    let ran = harness.draft("approve", "", event, Some(APPROVES)).await;
    assert_ne!(ran.code, 0, "{}", ran.readback);
    assert!(ran.stderr.contains("is not a message of the operator"), "{}", ran.stderr);
  }
  assert_eq!(harness.logged(event_types::DRAFT_REGISTERED), 0);
  assert!(harness.github.lock().unwrap().calls.is_empty());
}
