//! The listener end to end: a stub `gh` answers the poll's GraphQL queries in GitHub's shapes, and the real store,
//! triggers and task objects take what the poll delivers. No test reads GitHub.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use charliebot_agents::backend_pool::build_pool;
use charliebot_chat_threads::listener::{attach, turn};
use charliebot_chat_threads::thread_base::armed_batch_triggers;
use charliebot_core::RepoRoot;
use charliebot_core::run_kind::RunKind;
use charliebot_core::run_token::RunTokenClaims;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::turn::TurnContribution;
use charliebot_services::{FeatureContext, Late, RuntimeHooks, test_home};
use charliebot_session_api::listener_move::EloneMove;
use charliebot_session_api::{Handles, build_handles};
use charliebot_store::listener_files;
use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec};
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::completion::CompletionEvidence;
use charliebot_tasks::github_api::GhOutput;
use charliebot_tasks::session_archive::{interleave, point};
use charliebot_tasks::test_support::recovery_support::synthetic_run;
use chrono::{Duration, Utc};
use http::StatusCode;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;

use super::poll::Poller;
use super::query::{self, Batch, Read};
use super::turn::GithubTurn;
use super::{NAME, PullRequestRef, WAKE_PREFIX};

const BOT_LOGIN: &str = "synthetic-app";
const OPERATOR_LOGIN: &str = "operator-login";

/// What the stub `gh` answers from: the pull requests of `acme/widgets` by number, with each connection as a plain
/// list; the items one page holds; the ids of the pull requests and reviews that GitHub fails; and the replies that
/// replace its next answers.
struct GitHub {
  pulls: BTreeMap<u64, Value>,
  page: usize,
  failing: BTreeSet<String>,
  scripted: VecDeque<GhOutput>,
  calls: usize,
}

impl Default for GitHub {
  fn default() -> Self {
    let (pulls, failing, scripted) = Default::default();
    Self { pulls, page: 100, failing, scripted, calls: 0 }
  }
}

fn http(status: &str, headers: &[&str], body: &Value) -> GhOutput {
  let text = format!("HTTP/2.0 {status}\r\n{}\r\n\r\n{body}", headers.join("\r\n"));
  GhOutput { success: true, stdout: text.into_bytes(), stderr: String::new() }
}

fn no_network() -> GhOutput {
  GhOutput { success: false, stdout: Vec::new(), stderr: "gh: could not resolve host".to_string() }
}

fn rate_limit(reset: i64) -> GhOutput {
  let headers = ["X-RateLimit-Remaining: 0", &format!("X-RateLimit-Reset: {reset}")];
  http("403 Forbidden", &headers, &json!({}))
}

/// The text between `before` and the next `after` in `text`.
fn between<'a>(text: &'a str, before: &str, after: &str) -> Option<&'a str> {
  Some(text.split_once(before)?.1.split_once(after)?.0)
}

impl GitHub {
  fn answer(&mut self, args: &[String]) -> GhOutput {
    self.calls += 1;
    if let Some(reply) = self.scripted.pop_front() {
      return reply;
    }
    let query = args.last().unwrap().strip_prefix("query=").unwrap();
    let mut errors = Vec::new();
    let data = if let Some(ids) = between(query, "nodes(ids: ", ")") {
      let ids: Vec<String> = serde_json::from_str(ids).unwrap();
      let mut nodes = Vec::new();
      // The reviews come in the reverse of the asked order, so only their ids can match them.
      for (index, id) in ids.iter().enumerate().rev() {
        if self.failing.contains(id) {
          errors.push(json!({"type": "INTERNAL", "path": ["nodes", index]}));
          nodes.push(Value::Null);
        } else {
          nodes.push(json!({"id": id, "comments": self.page(self.node(id), "comments", 0)}));
        }
      }
      json!({"nodes": nodes})
    } else if let Some(id) = between(query, "node(id: \"", "\"") {
      let connection = between(query, "... on ", "(").unwrap().rsplit(' ').next().unwrap();
      let after = between(query, "after: \"", "\"").unwrap().parse().unwrap();
      json!({"node": {(connection): self.page(self.node(id), connection, after)}})
    } else {
      let mut data = json!({"viewer": {"login": OPERATOR_LOGIN}});
      let asked =
        query.split(r#"repository(owner: "acme", name: "widgets") { pullRequest(number: "#);
      for (index, rest) in asked.skip(1).enumerate() {
        let number = rest.split_once(')').unwrap().0.parse().unwrap();
        let alias = format!("p{index}");
        if self.failing.contains(&format!("PR_{number}")) {
          errors.push(json!({"type": "INTERNAL", "path": [alias, "pullRequest"]}));
        } else if self.pulls.contains_key(&number) {
          data[&alias] = json!({"pullRequest": self.first_page(number)});
        } else {
          errors.push(json!({"type": "NOT_FOUND", "path": [alias]}));
        }
      }
      data
    };
    http("200 OK", &[], &json!({"data": data, "errors": errors}))
  }

  /// The pull request, check rollup or review with the id `id`.
  fn node(&self, id: &str) -> &Value {
    let mut nodes = self.pulls.values().flat_map(|pull| {
      let rollup = &pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
      [pull, rollup].into_iter().chain(pull["reviews"].as_array().unwrap())
    });
    nodes.find(|node| node["id"] == id).unwrap()
  }

  fn page(&self, node: &Value, connection: &str, after: usize) -> Value {
    let items = node[connection].as_array().unwrap();
    let end = items.len().min(after + self.page);
    json!({"pageInfo": {"hasNextPage": end < items.len(), "endCursor": end.to_string()},
      "nodes": items[after..end]})
  }

  /// The pull request as the batch query reads it, which asks for no inline comment.
  fn first_page(&self, number: u64) -> Value {
    let mut pull = self.pulls[&number].clone();
    for review in pull["reviews"].as_array_mut().unwrap() {
      review.as_object_mut().unwrap().remove("comments");
    }
    for connection in ["reviews", "comments", "timelineItems"] {
      pull[connection] = self.page(&pull, connection, 0);
    }
    let rollup = &mut pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
    rollup["contexts"] = self.page(rollup, "contexts", 0);
    pull
  }
}

/// An open pull request with nothing on it.
fn pull(number: u64) -> Value {
  json!({
    "id": format!("PR_{number}"), "title": "Synthetic change",
    "url": format!("https://github.com/acme/widgets/pull/{number}"), "state": "OPEN",
    "mergedAt": null, "closedAt": null, "mergeable": "MERGEABLE", "headRefOid": "head1",
    "baseRefOid": "base1", "baseRefName": "main", "reviews": [], "comments": [], "timelineItems": [],
    "commits": {"nodes": [{"commit": {"statusCheckRollup": {"id": format!("SCR_{number}"), "contexts": []}}}]},
  })
}

/// A pull request whose list `connection` holds `items`.
fn pull_with(number: u64, connection: &str, items: Value) -> Value {
  let mut pull = pull(number);
  pull[connection] = items;
  pull
}

fn author(login: &str) -> Value {
  json!({"login": login, "__typename": if login.ends_with("-bot") { "Bot" } else { "User" }})
}

fn comment(id: &str, login: &str, body: &str) -> Value {
  json!({"id": id, "body": body, "url": format!("https://github.com/x/{id}"),
    "createdAt": "2026-01-01T00:00:00Z", "author": author(login)})
}

/// A review with the inline comments `findings`, each on line 224.
fn review(id: &str, login: &str, state: &str, body: &str, findings: &[&str]) -> Value {
  let findings = findings.iter().map(|id| {
    json!({"id": id, "body": "the wrong field", "path": "src/a.rs", "line": null, "originalLine": 224,
      "url": format!("https://github.com/x/{id}"), "author": author(login)})
  });
  json!({"id": id, "state": state, "body": body, "url": format!("https://github.com/x/{id}"),
    "submittedAt": "2026-01-01T00:00:01Z", "author": author(login), "comments": findings.collect::<Vec<_>>()})
}

fn check_run(id: &str, conclusion: &str, at: &str) -> Value {
  json!({"__typename": "CheckRun", "id": id, "name": "unit tests", "conclusion": conclusion,
    "completedAt": at, "detailsUrl": "https://github.com/x/run"})
}

fn set_checks(pull: &mut Value, checks: Value) {
  pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"] = checks;
}

/// A pull request that ended `minutes_ago` as `state`, with one timeline event by `login` for each of `events`: its
/// type and the seconds after the end that GitHub recorded it at.
fn ended(number: u64, state: &str, login: &str, minutes_ago: i64, events: &[(&str, i64)]) -> Value {
  let end = Utc::now() - Duration::minutes(minutes_ago);
  let events = events.iter().map(|(kind, seconds)| {
    json!({"__typename": kind, "id": format!("{kind}_{seconds}"), "actor": author(login),
      "createdAt": (end + Duration::seconds(*seconds)).to_rfc3339()})
  });
  let mut pull = pull_with(number, "timelineItems", events.collect());
  pull["state"] = json!(state);
  pull["closedAt"] = json!(end.to_rfc3339());
  pull
}

struct Home {
  dir: TempDir,
  features: Arc<FeatureContext>,
  handles: Arc<Handles>,
  gh: Mutex<GitHub>,
}

impl Home {
  fn new() -> Self {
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
    Self { dir, features, handles, gh: Mutex::default() }
  }

  /// A home whose manager session `s1` listens to the pull requests `states`, numbered from 1.
  async fn listening(states: Vec<Value>) -> Self {
    let home = Self::new();
    home.session("s1", TaskProfile::Manager, None).await;
    for (number, state) in (1..).zip(states) {
      let link = format!("https://github.com/Acme/Widgets/pull/{number}/files#diff");
      attach::attach(&home.handles, "s1", &link, Some(NAME), false, false).await.unwrap();
      home.gh().pulls.insert(number, state);
    }
    home
  }

  async fn session(&self, id: &str, profile: TaskProfile, parent: Option<&str>) {
    let task = TaskSpec {
      goal: "Synthetic task".to_string(),
      approver: TaskApprover::Parent,
      ..TaskSpec::default()
    };
    let request = CreateTask {
      request_id: format!("create-{id}"),
      task_parent_id: parent.map(str::to_string),
      profile,
      task: Some(task),
      name: None,
      backend: Some("synthetic".to_string()),
      group: None,
      session_id: Some(id.to_string()),
    };
    self.features.store.create_task(request, TaskCaller::Operator, Map::new()).await.unwrap();
  }

  fn gh(&self) -> MutexGuard<'_, GitHub> {
    self.gh.lock().unwrap()
  }

  /// One poll by `poller`.
  async fn poll_with(&self, poller: &mut Poller) {
    let run = |args: Vec<String>| std::future::ready(Ok(self.gh().answer(&args)));
    poller.poll(&self.handles, &run).await.unwrap();
  }

  /// One poll by a new process.
  async fn poll(&self) {
    self.poll_with(&mut Poller::default()).await;
  }

  fn events(&self, session: &str) -> Vec<Value> {
    let events = self.features.store.load_chat_events_sync(session).unwrap();
    events.iter().map(|event| event.to_value()).collect()
  }

  /// The GitHub inputs that `session` holds.
  fn messages(&self, session: &str) -> Vec<Value> {
    self.events(session).into_iter().filter(|event| event.get(NAME).is_some()).collect()
  }

  async fn wakes(&self) -> usize {
    armed_batch_triggers(WAKE_PREFIX, &self.features, "s1").await.unwrap().len()
  }

  /// The keys of the pull requests the session listens to.
  fn places(&self, session: &str) -> Vec<String> {
    let home = &self.features.store.config().charliebot_home;
    let places = listener_files::listeners_of_session(home, NAME, session).unwrap();
    places.into_iter().map(|(key, _)| key).collect()
  }

  fn state(&self) -> String {
    self.features.store.task_state("s1").unwrap()
  }

  /// A run record of `s1` over the message `input`, live under this process.
  async fn live_run(&self, run_id: &str, input: Option<&Value>) {
    let mut run = synthetic_run("s1", run_id, RunKind::ManagerTurn);
    run.input_event_ids = input.iter().map(|input| input["id"].as_str().unwrap().into()).collect();
    let guard = self.features.store.control_lock().await;
    self.features.store.register_run_locked(&guard, "s1", run, None).await.unwrap();
    drop(guard);
    let pid = std::process::id();
    let start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
    self.features.store.record_launch("s1", run_id, pid, &start).await.unwrap();
  }

  /// The elone of the session's whole history, by the steps of the route. Returns the successor's id.
  async fn elone(&self, session_id: &str) -> String {
    let places = EloneMove::new(Arc::clone(&self.handles));
    let _locks = places.lock_places(session_id).await.unwrap();
    let tasks = &self.handles.tasks;
    let index = i64::try_from(self.events(session_id).len()).unwrap() - 1;
    let elone = self
      .features
      .store
      .elone_session(session_id, index, None, &places, &*tasks.dispatch, &*tasks.completion)
      .await;
    places.finish().await.unwrap();
    elone.unwrap().id
  }

  /// Archives `s1` as `caller` and returns the answer.
  async fn archive(&self, caller: CallerIdentity, evidence: CompletionEvidence) -> (usize, Value) {
    let completion = &self.handles.tasks.completion;
    completion.archive_task("s1", "archive-1", &evidence, &caller, false).await.unwrap()
  }
}

#[tokio::test]
async fn each_kind_of_news_stores_its_message_and_wakes_once_and_repeats_nothing() {
  // The page folds and trims what it draws; the session reads the body as GitHub holds it.
  let marked = "<!-- {\"id\": 1} -->\n**Bold.**\n<details><summary>More</summary>x</details>";
  let mut two_findings = review("R_1", "review-bot", "COMMENTED", "summary", &["RC_1", "RC_2"]);
  two_findings["comments"][0]["body"] = json!(marked);
  two_findings["comments"][1]["originalLine"] = Value::Null;
  let mut mixed = pull_with(4, "comments", json!([comment("IC_9", "colleague", "a question")]));
  mixed["reviews"] = json!([review("R_9", "colleague", "APPROVED", "", &[])]);
  mixed["mergeable"] = json!("CONFLICTING");
  set_checks(
    &mut mixed,
    json!([
      check_run("CR_1", "FAILURE", "2026-01-01T00:00:02Z"),
      check_run("CR_2", "SUCCESS", "2026-01-01T00:00:02Z"),
      {"__typename": "StatusContext", "id": "SC_1", "context": "lint", "state": "ERROR",
        "createdAt": "2026-01-01T00:00:03Z", "targetUrl": "https://github.com/x/lint"},
    ]),
  );
  let states = [
    pull_with(
      1,
      "reviews",
      json!([two_findings, review("R_2", "colleague", "CHANGES_REQUESTED", "please fix", &[]),]),
    ),
    // A bot's summary with no finding, an unsent or empty review, a bot's comment and our posts are no news.
    pull_with(
      2,
      "reviews",
      json!([
        review("R_3", "review-bot", "COMMENTED", "looks fine", &[]),
        review("R_4", "colleague", "PENDING", "not sent", &[]),
        review("R_5", OPERATOR_LOGIN, "APPROVED", "mine", &["RC_5"]),
        review("R_6", "colleague", "COMMENTED", "", &[]),
      ]),
    ),
    pull_with(
      3,
      "comments",
      json!([
        comment("IC_1", "review-bot", "bot chatter"),
        comment("IC_2", "Synthetic-App[bot]", "the App's own post"),
        comment("IC_3", "colleague", &"é".repeat(4_001)),
      ]),
    ),
    mixed,
    // GitHub records a close beside a merge, which is one message. An earlier close is news of its own.
    ended(5, "MERGED", "colleague", 1, &[("MergedEvent", 0), ("ClosedEvent", 5)]),
    ended(6, "MERGED", "colleague", 1, &[("ClosedEvent", -6), ("MergedEvent", 0)]),
    ended(7, "MERGED", OPERATOR_LOGIN, 1, &[("MergedEvent", 0)]),
    ended(8, "CLOSED", "colleague", 1, &[("ClosedEvent", 0)]),
  ];
  let expected = format!(
    "\
[bot review-bot] Acme/Widgets#1 Synthetic change
https://github.com/acme/widgets/pull/1
**Review**: summary
https://github.com/x/R_1
**Review finding** on `src/a.rs:224`: {marked}
https://github.com/x/RC_1
**Review finding** on `src/a.rs`: the wrong field
https://github.com/x/RC_2
[other colleague] Acme/Widgets#1 Synthetic change
https://github.com/acme/widgets/pull/1
**Review** (changes requested): please fix
https://github.com/x/R_2
[other colleague] Acme/Widgets#3 Synthetic change
https://github.com/acme/widgets/pull/3
**Comment**: {}
[cut; the link has the rest]
https://github.com/x/IC_3
[other colleague] Acme/Widgets#4 Synthetic change
https://github.com/acme/widgets/pull/4
**Comment**: a question
https://github.com/x/IC_9
[other colleague] Acme/Widgets#4 Synthetic change
https://github.com/acme/widgets/pull/4
**Review** (approved)
https://github.com/x/R_9
[bot GitHub checks] Acme/Widgets#4 Synthetic change
https://github.com/acme/widgets/pull/4
**Check failed**: unit tests
https://github.com/x/run
**Check failed**: lint
https://github.com/x/lint
[bot GitHub] Acme/Widgets#4 Synthetic change
https://github.com/acme/widgets/pull/4
**Merge conflict**: the branch conflicts with its base `main`
[bot colleague] Acme/Widgets#5 Synthetic change (merged)
https://github.com/acme/widgets/pull/5
**Merged** by colleague
[bot colleague] Acme/Widgets#6 Synthetic change (merged)
https://github.com/acme/widgets/pull/6
**Closed** without merging by colleague
[bot colleague] Acme/Widgets#6 Synthetic change (merged)
https://github.com/acme/widgets/pull/6
**Merged** by colleague
[bot colleague] Acme/Widgets#8 Synthetic change (closed)
https://github.com/acme/widgets/pull/8
**Closed** without merging by colleague",
    "é".repeat(4_000)
  );
  // Pages of one item read the same as pages of a hundred.
  for page in [100, 1] {
    let home = Home::listening(states.to_vec()).await;
    home.gh().page = page;

    home.poll().await;

    let messages = home.messages("s1");
    let shown = messages.iter().map(|message| {
      let role = message[NAME]["sender_role"].as_str().unwrap();
      let writer = &message[NAME][if role == "bot" { "bot_id" } else { "sender_user_id" }];
      assert_eq!(
        [&message["type"], writer],
        ["agent_message", message["from_session_name"].as_str().unwrap()]
      );
      format!("[{role} {}] {}", writer.as_str().unwrap(), message["content"].as_str().unwrap())
    });
    assert_eq!(shown.collect::<Vec<_>>().join("\n"), expected, "pages of {page}");
    assert_eq!(home.wakes().await, 1, "one poll wakes once");

    home.poll().await;
    assert_eq!(home.messages("s1"), messages, "a new process stores nothing again");

    // A bot's finding alone leaves the turn full; a colleague's review makes it read-only.
    for (message, read_only) in messages.iter().zip([false, true]) {
      let run = format!("run-{read_only}");
      home.live_run(&run, Some(message)).await;
      assert_eq!(turn::is_read_only(&home.features, "s1", &run).await.unwrap(), read_only);
    }
  }
}

/// One batch read of the pull requests `numbers`.
async fn read_batch(gh: &Mutex<GitHub>, numbers: &[u64]) -> Batch {
  let pulls: Vec<PullRequestRef> = numbers
    .iter()
    .map(|number| PullRequestRef::from_key(&format!("acme.widgets.{number}")).unwrap())
    .collect();
  let run = |args: Vec<String>| std::future::ready(Ok(gh.lock().unwrap().answer(&args)));
  query::read(&run, &pulls).await.unwrap()
}

/// Whether each read of the batch was found. Each review found holds its own finding, `of_<review id>`.
fn found_with_findings(batch: Batch) -> Vec<bool> {
  let Batch::Reads { reads, .. } = batch else { panic!("rate limited") };
  let own = |review: &Value| {
    review["comments"]["nodes"][0]["id"] == format!("of_{}", review["id"].as_str().unwrap())
  };
  let found = |read: &Read| match read {
    Read::Found(pull) => {
      assert!(pull["reviews"]["nodes"].as_array().unwrap().iter().all(own), "{pull}");
      true
    }
    Read::NotFound | Read::Failed(_) => false,
  };
  reads.iter().map(found).collect()
}

/// The stub over pull requests with these counts of reviews, each review with one finding.
fn reviewed(counts: &[usize]) -> Mutex<GitHub> {
  let pulls = (1..).zip(counts).map(|(number, count)| {
    let reviews = (0..*count).map(|index| {
      let id = format!("R_{number}_{index}");
      review(&id, "colleague", "COMMENTED", "", &[&format!("of_{id}")])
    });
    (number, pull_with(number, "reviews", reviews.collect()))
  });
  Mutex::new(GitHub { pulls: pulls.collect(), ..GitHub::default() })
}

#[tokio::test]
async fn each_review_gets_its_own_comments_from_one_more_query_for_a_hundred_reviews() {
  // The queries of each batch: the batch itself, a later page of the reviews, and the comments of up to 100 reviews.
  for (counts, calls) in [(vec![0], 1), (vec![1, 0, 2], 2), (vec![101], 4)] {
    let gh = reviewed(&counts);
    let numbers: Vec<u64> = (1..).take(counts.len()).collect();
    assert!(found_with_findings(read_batch(&gh, &numbers).await).iter().all(|found| *found));
    assert_eq!(gh.lock().unwrap().calls, calls, "{counts:?}");
  }
}

#[tokio::test]
async fn a_review_without_its_comments_fails_its_pull_request() {
  let gh = reviewed(&[1, 1, 0]);
  gh.lock().unwrap().failing.insert("R_1_0".to_string());
  assert_eq!(found_with_findings(read_batch(&gh, &[1, 2, 3]).await), [false, true, true]);

  // The first reply answers the batch query, the second the comments query.
  let script = |second: GhOutput| {
    let mut gh = gh.lock().unwrap();
    let data = json!({"viewer": {"login": OPERATOR_LOGIN}, "p0": {"pullRequest": gh.first_page(1)},
      "p1": {"pullRequest": gh.first_page(3)}});
    gh.scripted = VecDeque::from([http("200 OK", &[], &json!({"data": data})), second]);
  };
  script(no_network());
  assert_eq!(found_with_findings(read_batch(&gh, &[1, 3]).await), [false, true]);
  script(rate_limit(4_000_000_000));
  assert!(matches!(read_batch(&gh, &[1, 3]).await, Batch::RateLimited { reset: 4_000_000_000 }));
}

#[tokio::test]
async fn a_message_is_stored_once_and_keeps_its_wake_over_a_lost_write_and_a_move() {
  let state = pull_with(1, "comments", json!([comment("IC_1", "colleague", "a question")]));
  let home = Home::listening(vec![state]).await;
  let file = home.dir.path().join("listeners/github/acme.widgets.1.json");
  let before = std::fs::read(&file).unwrap();
  home.poll().await;
  // The process ended after it stored the message, before the listener file and the wake.
  std::fs::write(&file, before).unwrap();
  for trigger in armed_batch_triggers(WAKE_PREFIX, &home.features, "s1").await.unwrap() {
    home.handles.triggers.cancel_trigger("s1", &trigger.id).await.unwrap();
  }

  home.poll().await;
  assert_eq!((home.wakes().await, home.messages("s1").len()), (1, 1));

  home.session("s2", TaskProfile::Manager, None).await;
  let link = "https://github.com/acme/widgets/pull/1";
  attach::attach(&home.handles, "s2", link, None, true, false).await.unwrap();
  let moved = home.messages("s2").len();
  home.poll().await;
  assert_eq!(home.messages("s2").len(), moved, "the file moved with what was received");
}

/// An elone between the poll's store and its wake: the successor alone holds the message and the wake.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_elone_before_the_polls_wake_leaves_the_message_to_the_successor() {
  let home = Arc::new(Home::new());
  home.session("s-elone", TaskProfile::Manager, None).await;
  let link = "https://github.com/acme/widgets/pull/1";
  attach::attach(&home.handles, "s-elone", link, Some(NAME), false, false).await.unwrap();
  let state = pull_with(1, "comments", json!([comment("IC_1", "colleague", "a question")]));
  home.gh().pulls.insert(1, state);
  let (done, successor) = tokio::sync::oneshot::channel();
  interleave::hold(point::FOLLOW_STORED, "s-elone", {
    let home = Arc::clone(&home);
    move || Box::pin(async move { done.send(home.elone("s-elone").await).unwrap() })
  });

  home.poll().await;

  let next = successor.await.expect("the elone ran");
  let dispatch = &home.handles.tasks.dispatch;
  assert_eq!(dispatch.pending_inputs("s-elone").unwrap().len(), 0);
  assert_eq!(home.messages(&next).len(), 1);
  let wakes = |id| armed_batch_triggers(WAKE_PREFIX, &home.features, id);
  assert_eq!(wakes("s-elone").await.unwrap().len(), 0);
  assert_eq!(wakes(&next).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_rerun_that_fails_again_and_a_returning_conflict_are_news_again() {
  let mut state = pull(1);
  let home = Home::listening(vec![state.clone()]).await;
  // GitHub answers UNKNOWN while it works the merge out, which neither ends a conflict nor starts one.
  for (conclusion, minute, mergeable, messages) in [
    ("SUCCESS", 0, "UNKNOWN", 0),
    ("FAILURE", 0, "CONFLICTING", 2),
    ("SUCCESS", 5, "UNKNOWN", 2),
    ("SUCCESS", 5, "CONFLICTING", 2),
    ("SUCCESS", 5, "MERGEABLE", 2),
    ("FAILURE", 10, "CONFLICTING", 4),
  ] {
    let at = format!("2026-01-01T00:{minute:02}:00Z");
    set_checks(&mut state, json!([check_run("CR_1", conclusion, &at)]));
    state["mergeable"] = json!(mergeable);
    state["baseRefOid"] = json!(at);
    home.gh().pulls.insert(1, state.clone());
    home.poll().await;
    assert_eq!(home.messages("s1").len(), messages, "{conclusion} {mergeable}");
  }
}

#[tokio::test]
async fn a_worker_listens_for_its_manager_and_a_held_pull_request_stays() {
  let home = Home::new();
  home.session("boss", TaskProfile::Manager, None).await;
  home.session("other", TaskProfile::Manager, None).await;
  home.session("hand", TaskProfile::Worker, Some("boss")).await;
  let link = "https://github.com/acme/widgets/pull/7";

  attach::attach(&home.handles, "hand", link, Some(NAME), false, true).await.unwrap();

  assert_eq!((home.places("boss").len(), home.places("hand").len()), (1, 0));
  let held =
    attach::attach(&home.handles, "other", link, Some(NAME), false, false).await.unwrap_err();
  assert_eq!(held.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_missing_pull_request_ends_and_other_failures_wait() {
  let talks = pull_with(3, "comments", json!([comment("IC_1", "colleague", "hello")]));
  let home = Home::listening(vec![pull(1), pull(2), talks]).await;
  home.gh().pulls.remove(&1);
  home.gh().failing.insert("PR_2".to_string());
  let mut poller = Poller::default();

  home.gh().scripted.push_back(no_network());
  home.poll_with(&mut poller).await;
  home.gh().scripted.push_back(rate_limit(Utc::now().timestamp() + 3600));
  home.poll_with(&mut poller).await;
  home.poll_with(&mut poller).await;
  assert_eq!(home.gh().calls, 2, "no query goes out before the reset");
  assert_eq!(home.places("s1").len(), 3, "a failed or refused query ends nothing");

  home.poll().await;
  assert_eq!(home.places("s1"), ["acme.widgets.2", "acme.widgets.3"]);
  assert_eq!(home.messages("s1").len(), 1, "the others still deliver");
  assert!(home.events("s1").iter().any(|event| event["kind"] == "not_found"));
}

#[tokio::test]
async fn a_self_archive_waits_until_the_merge_is_fifteen_minutes_old_and_starts_no_run() {
  let merged = |ago| ended(1, "MERGED", OPERATOR_LOGIN, ago, &[("MergedEvent", 0)]);
  let home = Home::listening(vec![merged(10)]).await;
  home.live_run("run-1", None).await;
  let claims =
    RunTokenClaims { session_id: "s1".into(), run_id: "run-1".into(), agent: "synthetic".into() };
  let evidence = CompletionEvidence {
    summary: "done".to_string(),
    result_refs: vec!["run:run-1".to_string()],
    run_ids: vec!["run-1".to_string()],
    ..CompletionEvidence::default()
  };
  let (status, answer) = home.archive(CallerIdentity::Agent { claims }, evidence).await;
  assert_eq!(status, 202);
  assert!(answer["pending"].as_str().unwrap().contains("pull requests"), "{answer}");
  let guard = home.features.store.control_lock().await;
  let outcome = RunOutcome { exit_code: Some(0), ..RunOutcome::new(RunOutcomeKind::Success) };
  home.features.store.record_finish_locked(guard, "s1", "run-1", outcome).await.unwrap();
  home.handles.tasks.completion.recheck_close_requests("s1", "run-1").await.unwrap();
  home.poll().await;
  assert_eq!((home.state().as_str(), home.places("s1").len()), ("open", 1));
  let notice = |event: &Value| event["content"].to_string().contains("did not close");
  assert!(!home.events("s1").iter().any(notice), "the wait is silent");

  home.gh().pulls.insert(1, merged(16));
  home.poll().await;

  assert_eq!((home.state().as_str(), home.places("s1").len()), ("archived", 0));
}

#[tokio::test]
async fn the_last_polls_finding_stays_wakes_and_keeps_the_rules() {
  let mut state = ended(1, "MERGED", "colleague", 20, &[("MergedEvent", 0)]);
  state["reviews"] = json!([review("R_1", "review-bot", "COMMENTED", "", &["RC_1"])]);
  let home = Home::listening(vec![state]).await;

  home.poll().await;

  assert!(home.places("s1").is_empty());
  assert_eq!((home.messages("s1").len(), home.wakes().await), (2, 1));
  let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).unwrap();
  let repo = RepoRoot::new(Some(checkout.as_os_str().to_os_string())).unwrap();
  let meta = home.features.store.load_task_meta("s1").await.unwrap();
  let handles = Late::default();
  handles.set(Arc::clone(&home.handles));
  let config = home.features.config.get().unwrap();
  let turn = GithubTurn { handles };
  let finding = &home.messages("s1")[0];
  assert_eq!(
    turn.agent_message_source(&meta, finding).unwrap(),
    "GitHub bot message from review-bot"
  );
  assert!(turn.input_preamble(&meta, finding).is_some());
  let segments = turn.instruction_segments(&meta, "manager_turn", &config, &repo).unwrap();
  let sources: Vec<&str> = segments
    .iter()
    .flat_map(|segment| segment.sources.iter().map(|source| source.source_ref.as_str()))
    .collect();
  assert_eq!(
    sources,
    [
      "prompts/github_listener.md",
      "prompts/thread_reply_redline.md",
      "prompts/thread_reply_format.md"
    ]
  );
}

#[tokio::test]
async fn an_operator_archive_is_immediate_and_the_next_poll_removes_the_place() {
  let state = pull_with(1, "comments", json!([comment("IC_1", "colleague", "late")]));
  let home = Home::listening(vec![state]).await;
  let hold = charliebot_tasks::listener_hold::reason(&home.features, "s1").unwrap();
  assert!(hold.is_some(), "the ttl gate and worker delivery wait on this");
  let (status, _) = home.archive(CallerIdentity::Operator, CompletionEvidence::default()).await;
  assert_eq!(status, 200);

  home.poll().await;

  assert_eq!((home.places("s1").len(), home.messages("s1").len()), (0, 0));
}

/// Take the control lock in another task, and archive `s1` under it 300 ms later.
async fn archive_under_the_lock(home: &Home) -> JoinHandle<()> {
  let features = Arc::clone(&home.features);
  let (held, holding) = tokio::sync::oneshot::channel();
  let writer = tokio::spawn(async move {
    let guard = features.store.control_lock().await;
    held.send(()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let event = charliebot_store::control_events::archived_close_event(
      "s1",
      "synthetic-archive",
      "archived by the user",
      None,
      None,
      None,
      charliebot_store::control_events::ACTOR_USER,
      &[],
      &[],
    );
    features.store.append_control_fact(&guard, "s1", event).await.unwrap();
    features.store.invalidate_tree_index();
    guard.release().await.unwrap();
  });
  holding.await.unwrap();
  writer
}

#[tokio::test]
#[ignore = "integration"]
async fn a_session_archived_while_a_poll_waits_for_the_lock_is_delivered_nothing() {
  let home = Home::listening(vec![pull(1)]).await;
  let news = json!([comment("IC_1", "colleague", "a question")]);
  home.gh().pulls.insert(1, pull_with(1, "comments", news));
  let events = home.events("s1").len();

  let writer = archive_under_the_lock(&home).await;
  home.poll().await;
  writer.await.unwrap();

  assert!(home.places("s1").is_empty());
  assert_eq!(home.events("s1").len(), events + 1, "only the archive fact");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_session_archived_between_a_deliverys_read_ahead_and_its_lock_is_delivered_nothing() {
  let home = Home::listening(vec![pull(1)]).await;
  let news = json!([comment("IC_1", "colleague", "a question")]);
  home.gh().pulls.insert(1, pull_with(1, "comments", news));
  let events = home.events("s1").len();

  // The listing is over when `gh` runs, so a lock taken here precedes the delivery, which reads ahead while the task
  // holds it.
  let writer = Mutex::new(None);
  let run = async |args: Vec<String>| {
    *writer.lock().unwrap() = Some(archive_under_the_lock(&home).await);
    Ok(home.gh().answer(&args))
  };
  let mut poller = Poller::default();
  poller.poll(&home.handles, &run).await.unwrap();
  writer.into_inner().unwrap().expect("gh ran").await.unwrap();

  assert_eq!(home.gh().calls, 1, "the pull request was listed and fetched");
  assert_eq!(home.events("s1").len(), events + 1, "only the archive fact");
}
