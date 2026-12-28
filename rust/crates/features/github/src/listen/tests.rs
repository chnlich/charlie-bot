//! The listener end to end: a stub `gh` answers the poll's GraphQL queries in GitHub's shapes, and the real store,
//! triggers and task objects take what the poll delivers. No test reads GitHub.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use charliebot_agents::backend_pool::build_pool;
use charliebot_chat_threads::listener::{attach, turn};
use charliebot_chat_threads::thread_base::armed_batch_triggers;
use charliebot_core::RepoRoot;
use charliebot_core::run_kind::RunKind;
use charliebot_core::run_token::RunTokenClaims;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::turn::TurnContribution;
use charliebot_services::{FeatureContext, Late, RuntimeHooks, test_home};
use charliebot_session_api::{Handles, build_handles};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{SessionMetadata, TaskApprover, TaskProfile, TaskSpec};
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::completion::CompletionEvidence;
use charliebot_tasks::github_api::GhOutput;
use charliebot_tasks::test_support::recovery_support::synthetic_run;
use chrono::{Duration, Utc};
use http::StatusCode;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use super::poll::Poller;
use super::query::{self, Batch, Read};
use super::turn::GithubTurn;
use super::{NAME, PullRequestRef, WAKE_PREFIX};

const BOT_LOGIN: &str = "synthetic-app";
const OPERATOR_LOGIN: &str = "operator-login";

/// The stub `gh`: the pull requests it knows by `owner/repo#number`, the later pages by node id, and replies that
/// replace its next answers.
#[derive(Default)]
struct Gh {
  pulls: Mutex<BTreeMap<String, Value>>,
  pages: Mutex<BTreeMap<String, Value>>,
  errors: Mutex<BTreeMap<String, Value>>,
  scripted: Mutex<VecDeque<GhOutput>>,
  calls: Mutex<usize>,
}

fn http(status: &str, headers: &[&str], body: &Value) -> GhOutput {
  let mut text = format!("HTTP/2.0 {status}\r\n");
  for header in headers {
    text.push_str(&format!("{header}\r\n"));
  }
  text.push_str(&format!("\r\n{body}"));
  GhOutput { success: true, stdout: text.into_bytes(), stderr: String::new() }
}

/// The text between `before` and the next `after` in `text`.
fn between<'a>(text: &'a str, before: &str, after: &str) -> Option<&'a str> {
  text.split_once(before)?.1.split_once(after).map(|(inside, _)| inside)
}

impl Gh {
  fn answer(&self, args: &[String]) -> GhOutput {
    *self.calls.lock().unwrap() += 1;
    if let Some(reply) = self.scripted.lock().unwrap().pop_front() {
      return reply;
    }
    let query = args.last().unwrap().strip_prefix("query=").unwrap();
    if let Some(ids) = between(query, "nodes(ids: ", ")") {
      return self.review_comments(&serde_json::from_str::<Vec<String>>(ids).unwrap());
    }
    if let Some(id) = between(query, "node(id: \"", "\"") {
      let page = self.pages.lock().unwrap().get(id).cloned().expect("the test holds the page");
      return http("200 OK", &[], &json!({"data": {"node": page}}));
    }
    let mut data = json!({"viewer": {"login": OPERATOR_LOGIN}});
    let mut errors = Vec::new();
    for index in 0.. {
      let Some(rest) = query.split_once(&format!("p{index}: repository(")).map(|(_, rest)| rest)
      else {
        break;
      };
      let owner = between(rest, "owner: \"", "\"").unwrap();
      let repo = between(rest, "name: \"", "\"").unwrap();
      let number = between(rest, "pullRequest(number: ", ")").unwrap();
      let name = format!("{owner}/{repo}#{number}").to_lowercase();
      let alias = format!("p{index}");
      if let Some(error) = self.errors.lock().unwrap().get(&name) {
        let mut error = error.clone();
        error["path"] = json!([alias, "pullRequest"]);
        errors.push(error);
        data[&alias] = json!({"pullRequest": null});
      } else {
        match self.pulls.lock().unwrap().get(&name) {
          Some(pull) => {
            // The batch query asks for no inline comment.
            let mut pull = pull.clone();
            for review in pull["reviews"]["nodes"].as_array_mut().unwrap() {
              review.as_object_mut().unwrap().remove("comments");
            }
            data[&alias] = json!({"pullRequest": pull});
          }
          None => {
            errors.push(json!({"type": "NOT_FOUND", "path": [alias]}));
            data[&alias] = Value::Null;
          }
        }
      }
    }
    let mut body = json!({"data": data});
    if !errors.is_empty() {
      body["errors"] = Value::Array(errors);
    }
    http("200 OK", &[], &body)
  }

  /// The comments of the reviews `ids`, in the reverse of the asked order so that only the ids can match them. A
  /// review with a scripted error is null, and its error names the index of its asked id.
  fn review_comments(&self, ids: &[String]) -> GhOutput {
    let pulls = self.pulls.lock().unwrap();
    let mut nodes = Vec::new();
    let mut errors = Vec::new();
    for (index, id) in ids.iter().enumerate().rev() {
      if let Some(error) = self.errors.lock().unwrap().get(id) {
        let mut error = error.clone();
        error["path"] = json!(["nodes", index]);
        errors.push(error);
        nodes.push(Value::Null);
        continue;
      }
      let review = pulls
        .values()
        .flat_map(|pull| pull["reviews"]["nodes"].as_array().unwrap())
        .find(|review| review["id"] == id.as_str())
        .expect("the test holds the review");
      nodes.push(json!({"id": id, "comments": review["comments"]}));
    }
    let mut body = json!({"data": {"nodes": nodes}});
    if !errors.is_empty() {
      body["errors"] = Value::Array(errors);
    }
    http("200 OK", &[], &body)
  }

  fn set(&self, name: &str, pull: Value) {
    self.pulls.lock().unwrap().insert(name.to_string(), pull);
  }

  fn calls(&self) -> usize {
    *self.calls.lock().unwrap()
  }
}

/// One batch read of `acme/widgets` pull requests `numbers`.
async fn read_batch(gh: &Gh, numbers: &[u64]) -> Batch {
  let pulls: Vec<PullRequestRef> = numbers
    .iter()
    .map(|number| PullRequestRef::from_key(&format!("acme.widgets.{number}")).unwrap())
    .collect();
  let run = |args: Vec<String>| std::future::ready(Ok(gh.answer(&args)));
  query::read(&run, &pulls).await.unwrap()
}

fn reads(batch: Batch) -> Vec<Read> {
  match batch {
    Batch::Reads { reads, .. } => reads,
    Batch::RateLimited { reset } => panic!("rate limited until {reset}"),
  }
}

/// The ids of the comments of each review of one read.
fn comment_ids(read: &Read) -> Vec<Vec<&str>> {
  let Read::Found(pull) = read else { panic!("the pull request was not found") };
  let reviews = pull["reviews"]["nodes"].as_array().unwrap();
  reviews
    .iter()
    .map(|review| {
      let comments = review["comments"]["nodes"].as_array().unwrap();
      comments.iter().map(|comment| comment["id"].as_str().unwrap()).collect()
    })
    .collect()
}

/// A pull request with one review for each id, each with one finding named after it.
fn reviewed(number: u64, ids: &[&str]) -> Value {
  let mut state = pull(number);
  state["reviews"] = connection(
    ids
      .iter()
      .map(|id| {
        let findings = vec![finding(&format!("of_{id}"), "colleague")];
        review(id, "colleague", "COMMENTED", "", findings)
      })
      .collect(),
  );
  state
}

#[tokio::test]
async fn each_review_gets_its_own_comments_from_one_more_query_for_a_hundred_reviews() {
  let gh = Gh::default();
  gh.set("acme/widgets#1", pull(1));
  read_batch(&gh, &[1]).await;
  assert_eq!(gh.calls(), 1, "no review, no second query");

  let mut long = reviewed(2, &["R_2"]);
  long["reviews"]["nodes"][0]["comments"]["pageInfo"] =
    json!({"hasNextPage": true, "endCursor": "c1"});
  gh.set("acme/widgets#2", long);
  gh.set("acme/widgets#3", reviewed(3, &["R_3", "R_4"]));
  gh.pages.lock().unwrap().insert(
    "R_2".to_string(),
    json!({"comments": connection(vec![finding("later", "colleague")])}),
  );
  let found = reads(read_batch(&gh, &[2, 3]).await);
  assert_eq!(gh.calls(), 1 + 3, "the batch, the comments and one later page");
  assert_eq!(comment_ids(&found[0]), [["of_R_2", "later"]]);
  assert_eq!(comment_ids(&found[1]), [["of_R_3"], ["of_R_4"]]);

  let ids: Vec<String> = (0..101).map(|index| format!("R_many_{index}")).collect();
  gh.set("acme/widgets#4", reviewed(4, &ids.iter().map(String::as_str).collect::<Vec<_>>()));
  let before = gh.calls();
  let found = reads(read_batch(&gh, &[4]).await);
  assert_eq!(gh.calls() - before, 3, "the batch and two comment queries");
  assert_eq!(comment_ids(&found[0])[100], ["of_R_many_100"]);
}

#[tokio::test]
async fn a_review_without_its_comments_fails_its_pull_request() {
  let gh = Gh::default();
  gh.set("acme/widgets#1", reviewed(1, &["R_1"]));
  gh.set("acme/widgets#2", reviewed(2, &["R_2"]));
  gh.set("acme/widgets#3", pull(3));

  gh.errors.lock().unwrap().insert("R_1".to_string(), json!({"type": "INTERNAL"}));
  let found = reads(read_batch(&gh, &[1, 2, 3]).await);
  assert!(matches!(found[..], [Read::Failed(_), Read::Found(_), Read::Found(_)]));

  // The first reply answers the batch query, the second the comments query.
  let batch_body = json!({"data": {"viewer": {"login": OPERATOR_LOGIN},
    "p0": {"pullRequest": reviewed(1, &["R_1"])}, "p1": {"pullRequest": pull(3)}}});
  let script = |second: GhOutput| {
    let mut scripted = gh.scripted.lock().unwrap();
    scripted.push_back(http("200 OK", &[], &batch_body));
    scripted.push_back(second);
  };
  gh.errors.lock().unwrap().clear();
  script(GhOutput { success: false, stdout: Vec::new(), stderr: "gh: no network".to_string() });
  let found = reads(read_batch(&gh, &[1, 3]).await);
  assert!(matches!(found[..], [Read::Failed(_), Read::Found(_)]));

  let headers = ["X-RateLimit-Remaining: 0", "X-RateLimit-Reset: 4000000000"];
  script(http("403 Forbidden", &headers, &json!({})));
  assert!(matches!(read_batch(&gh, &[1, 3]).await, Batch::RateLimited { reset: 4_000_000_000 }));
}

fn connection(nodes: Vec<Value>) -> Value {
  json!({"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": nodes})
}

/// An open pull request with nothing on it.
fn pull(number: u64) -> Value {
  json!({
    "id": format!("PR_{number}"), "number": number, "title": "Synthetic change",
    "url": format!("https://github.com/acme/widgets/pull/{number}"), "state": "OPEN",
    "mergedAt": null, "closedAt": null, "mergeable": "MERGEABLE", "headRefOid": "head1",
    "baseRefOid": "base1", "baseRefName": "main", "reviews": connection(vec![]),
    "comments": connection(vec![]), "timelineItems": connection(vec![]),
    "commits": {"nodes": [{"commit": {"id": "C_1", "statusCheckRollup": {"contexts": connection(vec![])}}}]},
  })
}

fn author(login: &str) -> Value {
  let kind = if login.ends_with("-bot") { "Bot" } else { "User" };
  json!({"login": login, "__typename": kind})
}

fn comment(id: &str, login: &str, body: &str) -> Value {
  json!({"id": id, "body": body, "url": format!("https://github.com/x/{id}"),
    "createdAt": "2026-01-01T00:00:00Z", "author": author(login)})
}

fn review(id: &str, login: &str, state: &str, body: &str, findings: Vec<Value>) -> Value {
  json!({"id": id, "state": state, "body": body, "url": format!("https://github.com/x/{id}"),
    "submittedAt": "2026-01-01T00:00:01Z", "author": author(login), "comments": connection(findings)})
}

fn finding(id: &str, login: &str) -> Value {
  json!({"id": id, "body": "the wrong field", "path": "src/a.rs", "line": 224, "originalLine": 224,
    "url": format!("https://github.com/x/{id}"), "createdAt": "2026-01-01T00:00:01Z", "author": author(login)})
}

fn check_run(id: &str, conclusion: &str, at: &str) -> Value {
  json!({"__typename": "CheckRun", "id": id, "name": "unit tests", "conclusion": conclusion,
    "completedAt": at, "detailsUrl": "https://github.com/x/run"})
}

fn set_checks(pull: &mut Value, checks: Vec<Value>) {
  pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"] = connection(checks);
}

fn ago(minutes: i64) -> String {
  (Utc::now() - Duration::minutes(minutes)).to_rfc3339()
}

fn merged(pull: &mut Value, login: &str, minutes_ago: i64) {
  let at = ago(minutes_ago);
  pull["state"] = json!("MERGED");
  pull["mergedAt"] = json!(at);
  pull["closedAt"] = json!(at);
  pull["timelineItems"] = connection(vec![
    json!({"__typename": "MergedEvent", "id": "ME_1", "createdAt": at, "actor": author(login)}),
    json!({"__typename": "ClosedEvent", "id": "CE_1", "createdAt": at, "actor": author(login)}),
  ]);
}

struct Home {
  _dir: TempDir,
  features: Arc<FeatureContext>,
  handles: Arc<Handles>,
  gh: Arc<Gh>,
}

impl Home {
  async fn new() -> Self {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), format!("github:\n  app_login: {BOT_LOGIN}\n"))
      .unwrap();
    std::fs::write(dir.path().join("credentials.yaml"), "charliebot:\n  access_key: synthetic\n")
      .unwrap();
    let late_tasks = Late::default();
    let late_handles = Late::default();
    let mut registry = RuntimeHooks::new();
    charliebot_tasks::test_support::plan_registry::register(&mut registry).unwrap();
    registry
      .install_package("runtime.tasks", |hooks| charliebot_tasks::register(hooks, &late_tasks))
      .unwrap();
    registry
      .install_package("features.github", |hooks| crate::register(hooks, &late_handles))
      .unwrap();
    let features = test_home::features_over(dir.path(), Arc::new(registry));
    let pool = build_pool(dir.path(), Arc::clone(&features.hooks), false);
    let handles = build_handles(Arc::clone(&features), pool);
    late_tasks.set(Arc::clone(&handles.tasks));
    late_handles.set(Arc::clone(&handles));
    Self { _dir: dir, features, handles, gh: Arc::default() }
  }

  async fn session(&self, id: &str, profile: TaskProfile, parent: Option<&str>) -> SessionMetadata {
    self
      .features
      .store
      .create_task(
        CreateTask {
          request_id: format!("create-{id}"),
          task_parent_id: parent.map(str::to_string),
          profile,
          task: Some(TaskSpec {
            goal: "Synthetic task".to_string(),
            approver: TaskApprover::Parent,
            ..TaskSpec::default()
          }),
          name: Some(format!("Synthetic {id}")),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: Some(id.to_string()),
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await
      .unwrap()
  }

  async fn manager(&self, id: &str) {
    self.session(id, TaskProfile::Manager, None).await;
  }

  async fn listen(&self, session: &str, number: u64) -> Value {
    let link = format!("https://github.com/Acme/Widgets/pull/{number}/files#diff");
    attach::attach(&self.handles, session, &link, Some(NAME), false, false).await.unwrap()
  }

  /// One poll by `poller`.
  async fn poll_with(&self, poller: &mut Poller) {
    let gh = Arc::clone(&self.gh);
    let run = move |args: Vec<String>| std::future::ready(Ok(gh.answer(&args)));
    poller.poll(&self.handles, &run).await.unwrap();
  }

  /// One poll by a new process.
  async fn poll(&self) {
    self.poll_with(&mut Poller::default()).await;
  }

  /// The GitHub inputs the session holds, as stored events.
  fn messages(&self, session: &str) -> Vec<Value> {
    self
      .features
      .store
      .load_chat_events_sync(session)
      .unwrap()
      .iter()
      .map(|event| event.to_value())
      .filter(|event| event.get(NAME).is_some())
      .collect()
  }

  fn texts(&self, session: &str) -> Vec<String> {
    self
      .messages(session)
      .iter()
      .map(|event| event["content"].as_str().unwrap().to_string())
      .collect()
  }

  async fn wakes(&self, session: &str) -> usize {
    armed_batch_triggers(WAKE_PREFIX, &self.features, session).await.unwrap().len()
  }

  async fn cancel_wakes(&self, session: &str) {
    for trigger in armed_batch_triggers(WAKE_PREFIX, &self.features, session).await.unwrap() {
      self.handles.triggers.cancel_trigger(session, &trigger.id).await.unwrap();
    }
  }

  fn places(&self, session: &str) -> Vec<(String, ListenerFile)> {
    listener_files::listeners_of_session(
      &self.features.store.config().charliebot_home,
      NAME,
      session,
    )
    .unwrap()
  }

  /// A run record over `inputs`, live under this process.
  async fn live_run(&self, session: &str, run_id: &str, inputs: &[String]) {
    let mut run = synthetic_run(session, run_id, RunKind::ManagerTurn);
    run.input_event_ids = inputs.to_vec();
    let guard = self.features.store.control_lock().await;
    self.features.store.register_run_locked(&guard, session, run, None).await.unwrap();
    drop(guard);
    let pid = std::process::id();
    let start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
    self.features.store.record_launch(session, run_id, pid, &start).await.unwrap();
  }
}

#[tokio::test]
async fn each_kind_of_news_stores_one_message_and_wakes_once_and_repeats_nothing() {
  let home = Home::new().await;
  home.manager("s1").await;
  let mut state = pull(1);
  // The page folds and trims what it draws; the session reads the body as GitHub holds it.
  let marked_body = "<!-- {\"id\": 1} -->\n**Bold.**\n<details><summary>More</summary>x</details>";
  let mut bot_finding = finding("RC_1", "review-bot");
  bot_finding["body"] = json!(marked_body);
  state["reviews"] = connection(vec![
    review("R_bot", "review-bot", "COMMENTED", "bot summary", vec![bot_finding]),
    review("R_person", "colleague", "CHANGES_REQUESTED", "please fix", vec![]),
    review("R_ok", "colleague", "APPROVED", "", vec![]),
    // A bot's summary with no finding, and our own review, enter nothing.
    review("R_summary", "review-bot", "COMMENTED", "looks fine", vec![]),
    review("R_ours", OPERATOR_LOGIN, "APPROVED", "mine", vec![finding("RC_ours", OPERATOR_LOGIN)]),
  ]);
  state["comments"] = connection(vec![
    comment("IC_1", "colleague", "a question"),
    comment("IC_bot", "review-bot", "bot chatter"),
    comment("IC_app", &format!("{BOT_LOGIN}[bot]"), "the App's own post"),
  ]);
  set_checks(
    &mut state,
    vec![
      check_run("CR_1", "FAILURE", "2026-01-01T00:00:02Z"),
      check_run("CR_2", "SUCCESS", "2026-01-01T00:00:02Z"),
      json!({"__typename": "StatusContext", "id": "SC_1", "context": "lint", "state": "ERROR",
        "createdAt": "2026-01-01T00:00:03Z", "targetUrl": "https://github.com/x/lint"}),
    ],
  );
  state["mergeable"] = json!("CONFLICTING");
  home.gh.set("acme/widgets#1", state.clone());
  let attached = home.listen("s1", 1).await;
  assert_eq!(attached["listener"]["place"], "acme.widgets.1");
  assert_eq!(attached["listener"]["label"], "GitHub Acme/Widgets#1");

  home.poll().await;

  let texts = home.texts("s1");
  assert_eq!(
    texts.len(),
    6,
    "review, two person reviews, comment, one checks message, conflict: {texts:#?}"
  );
  let all = texts.join("\n");
  for expected in [
    "changes requested",
    "(approved)",
    "a question",
    "**Merge conflict**",
    "https://github.com/acme/widgets/pull/1",
  ] {
    assert!(all.contains(expected), "{expected}: {all}");
  }
  let found = texts.iter().find(|text| text.contains("src/a.rs")).unwrap();
  assert!(
    found.ends_with(&format!(
      "**Review finding** on `src/a.rs:224`: {marked_body}\nhttps://github.com/x/RC_1"
    )),
    "{found}"
  );
  let checks = texts.iter().find(|text| text.contains("Check failed")).unwrap();
  assert!(checks.contains("unit tests") && checks.contains("lint"), "{checks}");
  assert!(
    !all.contains("bot chatter") && !all.contains("looks fine") && !all.contains("App's own"),
    "{all}"
  );
  let messages = home.messages("s1");
  for message in &messages {
    assert_eq!(message["type"], "agent_message");
    let block = &message[NAME];
    assert_eq!(block["place"], "acme.widgets.1");
    if block["sender_role"] == "bot" {
      assert!(block["bot_id"].is_string(), "{block}");
    } else {
      assert_eq!(block["sender_role"], "other");
      assert!(block["sender_user_id"].is_string(), "{block}");
    }
  }
  assert_eq!(home.wakes("s1").await, 1, "one poll wakes once");

  home.poll().await;
  assert_eq!(
    home.messages("s1").len(),
    6,
    "the same answer stores nothing again, also after a restart"
  );

  // A bot's finding alone leaves the turn full; a colleague's comment makes it read-only.
  let ids = |text: &str| -> Vec<String> {
    home
      .messages("s1")
      .iter()
      .filter(|event| event["content"].as_str().unwrap().contains(text))
      .map(|event| event["id"].as_str().unwrap().to_string())
      .collect()
  };
  home.live_run("s1", "run-finding", &ids("src/a.rs")).await;
  home.live_run("s1", "run-comment", &ids("a question")).await;
  assert!(!turn::is_read_only(&home.features, "s1", "run-finding").await.unwrap());
  assert!(turn::is_read_only(&home.features, "s1", "run-comment").await.unwrap());
}

#[tokio::test]
async fn a_stored_message_whose_wake_was_lost_wakes_after_a_restart() {
  let home = Home::new().await;
  home.manager("s1").await;
  let mut state = pull(1);
  state["comments"] = connection(vec![comment("IC_1", "colleague", "a question")]);
  home.gh.set("acme/widgets#1", state);
  home.listen("s1", 1).await;
  home.poll().await;
  home.cancel_wakes("s1").await;
  assert_eq!(home.wakes("s1").await, 0);

  home.poll().await;

  assert_eq!(home.wakes("s1").await, 1);
  assert_eq!(home.messages("s1").len(), 1);
}

#[tokio::test]
async fn a_rerun_that_fails_again_and_a_returning_conflict_are_news_again() {
  let home = Home::new().await;
  home.manager("s1").await;
  home.listen("s1", 1).await;
  let mut state = pull(1);
  let poll = async |state: &Value| {
    home.gh.set("acme/widgets#1", state.clone());
    home.poll().await;
  };
  set_checks(&mut state, vec![check_run("CR_1", "FAILURE", "2026-01-01T00:00:00Z")]);
  state["mergeable"] = json!("CONFLICTING");
  poll(&state).await;
  state["mergeable"] = json!("UNKNOWN");
  set_checks(&mut state, vec![check_run("CR_1", "SUCCESS", "2026-01-01T00:05:00Z")]);
  poll(&state).await;
  assert_eq!(home.messages("s1").len(), 2);
  state["mergeable"] = json!("MERGEABLE");
  poll(&state).await;
  state["mergeable"] = json!("CONFLICTING");
  state["baseRefOid"] = json!("base2");
  set_checks(&mut state, vec![check_run("CR_1", "FAILURE", "2026-01-01T00:10:00Z")]);
  poll(&state).await;

  assert_eq!(home.messages("s1").len(), 4, "{:#?}", home.texts("s1"));
}

#[tokio::test]
async fn pull_requests_that_share_a_commit_and_a_close_time_each_deliver_and_every_page_arrives() {
  let home = Home::new().await;
  home.manager("s1").await;
  let listeners = home.features.store.config().charliebot_home.join("listeners/slack");
  std::fs::create_dir_all(&listeners).unwrap();
  std::fs::write(
    listeners.join("T1-C2.json"),
    r#"{"session_id":"s1","label":"Slack #a","read_points":{}}"#,
  )
  .unwrap();
  for number in [1, 2, 3] {
    let mut state = pull(number);
    merged(&mut state, "colleague", 1);
    home.gh.set(&format!("acme/widgets#{number}"), state);
    home.listen("s1", number).await;
  }
  let mut many = pull(1);
  many["comments"] = json!({"pageInfo": {"hasNextPage": true, "endCursor": "c1"},
    "nodes": (0..100).map(|i| comment(&format!("IC_{i}"), "colleague", "note")).collect::<Vec<_>>()});
  home.gh.pages.lock().unwrap().insert(
    "PR_1".to_string(),
    json!({"comments": connection((100..121).map(|i| comment(&format!("IC_{i}"), "colleague", "note")).collect())}),
  );
  home.gh.set("acme/widgets#1", many);

  home.poll().await;

  let texts = home.texts("s1");
  assert_eq!(texts.iter().filter(|text| text.contains("**Comment**")).count(), 121);
  assert_eq!(texts.iter().filter(|text| text.contains("**Merged** by colleague")).count(), 2);
  assert!(!texts.iter().any(|text| text.contains("Closed")), "a merge is one message");
  assert!(listeners.join("T1-C2.json").exists());
  assert_eq!(home.places("s1").len(), 3);
}

#[tokio::test]
async fn a_worker_listens_for_its_manager_and_a_held_pull_request_stays() {
  let home = Home::new().await;
  home.manager("boss").await;
  home.manager("other").await;
  home.session("hand", TaskProfile::Worker, Some("boss")).await;
  let link = "https://github.com/acme/widgets/pull/7";

  attach::attach(&home.handles, "hand", link, Some(NAME), false, true).await.unwrap();

  assert_eq!(home.places("boss").len(), 1);
  assert!(home.places("hand").is_empty());
  let held =
    attach::attach(&home.handles, "other", link, Some(NAME), false, false).await.unwrap_err();
  assert_eq!(held.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn item_8_a_missing_pull_request_ends_and_other_failures_wait() {
  let home = Home::new().await;
  home.manager("s1").await;
  for number in [1, 2, 3] {
    home.listen("s1", number).await;
  }
  let mut state = pull(3);
  state["comments"] = connection(vec![comment("IC_1", "colleague", "hello")]);
  home.gh.set("acme/widgets#3", state);
  home.gh.errors.lock().unwrap().insert("acme/widgets#2".to_string(), json!({"type": "INTERNAL"}));
  let mut poller = Poller::default();

  home.gh.scripted.lock().unwrap().push_back(GhOutput {
    success: false,
    stdout: Vec::new(),
    stderr: "gh: could not resolve host".to_string(),
  });
  home.poll_with(&mut poller).await;
  assert_eq!(home.places("s1").len(), 3, "a failed query ends nothing");

  let reset = Utc::now().timestamp() + 3600;
  home.gh.scripted.lock().unwrap().push_back(http(
    "403 Forbidden",
    &["X-RateLimit-Remaining: 0", &format!("X-RateLimit-Reset: {reset}")],
    &json!({}),
  ));
  home.poll_with(&mut poller).await;
  let calls = home.gh.calls();
  home.poll_with(&mut poller).await;
  assert_eq!(home.gh.calls(), calls, "no query goes out before the reset");

  home.poll().await;
  let keys: Vec<String> = home.places("s1").into_iter().map(|(key, _)| key).collect();
  assert_eq!(keys, ["acme.widgets.2", "acme.widgets.3"], "only the not-found answer ends one");
  assert_eq!(home.texts("s1").len(), 1, "the others still deliver");
  let lines = home.features.store.load_chat_events_sync("s1").unwrap();
  assert!(lines.iter().any(|event| event.to_value()["kind"] == "not_found"));
}

#[tokio::test]
async fn a_finding_after_the_merge_arrives_and_the_waiting_self_archive_completes_without_a_run() {
  let home = Home::new().await;
  home.manager("s1").await;
  home.listen("s1", 1).await;
  home.live_run("s1", "run-1", &[]).await;
  let evidence = CompletionEvidence {
    summary: "done".to_string(),
    result_refs: vec!["run:run-1".to_string()],
    run_ids: vec!["run-1".to_string()],
    review_run_ids: Vec::new(),
    landing: None,
    user_finished: false,
  };
  let caller = CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: "s1".into(),
      run_id: "run-1".into(),
      agent: "synthetic".into(),
    },
  };
  let completion = Arc::clone(&home.handles.tasks.completion);
  let (status, answer) =
    completion.archive_task("s1", "archive-1", &evidence, &caller, false).await.unwrap();
  assert_eq!(status, 202);
  assert!(answer["pending"].as_str().unwrap().contains("pull requests"), "{answer}");
  let guard = home.features.store.control_lock().await;
  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.exit_code = Some(0);
  home.features.store.record_finish_locked(&guard, "s1", "run-1", outcome).await.unwrap();
  drop(guard);
  completion.recheck_close_requests("s1", "run-1").await.unwrap();
  assert_eq!(home.features.store.task_state("s1").unwrap(), "open", "the wait is silent");
  assert!(home.features.store.load_chat_events_sync("s1").unwrap().iter().all(|event| {
    !event.to_value()["content"].as_str().is_some_and(|text| text.contains("did not close"))
  }));

  let mut state = pull(1);
  merged(&mut state, OPERATOR_LOGIN, 10);
  home.gh.set("acme/widgets#1", state.clone());
  home.poll().await;
  assert_eq!(home.places("s1").len(), 1, "the listening runs on for 15 minutes");
  assert_eq!(home.features.store.task_state("s1").unwrap(), "open");

  merged(&mut state, OPERATOR_LOGIN, 16);
  home.gh.set("acme/widgets#1", state);
  home.poll().await;

  assert!(home.places("s1").is_empty());
  assert_eq!(home.features.store.task_state("s1").unwrap(), "archived");
  assert!(home.messages("s1").is_empty(), "our own merge is no message");
}

#[tokio::test]
async fn the_last_polls_finding_stays_wakes_and_keeps_the_rules() {
  let home = Home::new().await;
  home.manager("s1").await;
  let mut state = pull(1);
  merged(&mut state, "colleague", 20);
  state["reviews"] = connection(vec![review(
    "R_1",
    "review-bot",
    "COMMENTED",
    "",
    vec![finding("RC_1", "review-bot")],
  )]);
  home.gh.set("acme/widgets#1", state);
  home.listen("s1", 1).await;

  home.poll().await;

  assert!(home.places("s1").is_empty());
  assert_eq!(home.messages("s1").len(), 2);
  assert_eq!(home.wakes("s1").await, 1);
  let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).unwrap();
  let repo = RepoRoot::new(Some(checkout.as_os_str().to_os_string())).unwrap();
  let meta = home.features.store.load_task_meta("s1").await.unwrap();
  let late = Late::default();
  late.set(Arc::clone(&home.handles));
  let contribution = GithubTurn { handles: late };
  let segments = contribution
    .instruction_segments(&meta, "manager_turn", &home.features.config.get().unwrap(), &repo)
    .unwrap();
  assert_eq!(segments.len(), 2, "the GitHub part and the shared rules");
}

#[tokio::test]
async fn an_operator_archive_is_immediate_and_the_next_poll_removes_the_place() {
  let home = Home::new().await;
  home.manager("s1").await;
  home.listen("s1", 1).await;
  let mut state = pull(1);
  state["comments"] = connection(vec![comment("IC_1", "colleague", "late")]);
  home.gh.set("acme/widgets#1", state);
  assert!(
    charliebot_tasks::listener_hold::reason(&home.features, "s1").unwrap().is_some(),
    "the ttl gate and worker delivery wait on this"
  );
  let caller = CallerIdentity::Operator;
  let evidence = CompletionEvidence {
    summary: String::new(),
    result_refs: Vec::new(),
    run_ids: Vec::new(),
    review_run_ids: Vec::new(),
    landing: None,
    user_finished: false,
  };
  let (status, _) = home
    .handles
    .tasks
    .completion
    .archive_task("s1", "a-1", &evidence, &caller, false)
    .await
    .unwrap();
  assert_eq!(status, 200);

  home.poll().await;

  assert!(home.places("s1").is_empty());
  assert!(home.messages("s1").is_empty());
}
