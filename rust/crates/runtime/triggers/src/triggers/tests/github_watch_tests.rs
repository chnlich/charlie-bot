//! The `github_tests` watch against a fake GitHub: when it wakes, when it does not, and what it refuses.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use charliebot_store::trigger_files::{GithubRef, WatchTarget};
use charliebot_tasks::github_api::GhOutput;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::{
  SESSION_ID, add_task_node, feature_context, manager_value_over, scheduled_inputs, stop_waiters,
};
use crate::triggers::model::TriggerManager;

const HEAD_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Pull request 1 of `o/r`: its head, the check runs of each head and the workflow runs.
#[derive(Default)]
struct Fake {
  head: String,
  checks_a: Vec<Value>,
  checks_b: Vec<Value>,
  runs: Vec<Value>,
  /// Reads of the pull request that fail before the next one answers.
  failures: usize,
  /// The head that a push gives the pull request right after its next read.
  push_after_read: Option<String>,
  reads: usize,
}

impl Fake {
  fn answer(&mut self, endpoint: &str) -> (u16, Value) {
    let path = endpoint.split('?').next().unwrap_or_default();
    if !path.starts_with("repos/o/r/") {
      return (404, json!({ "message": "Not Found" }));
    }
    if path == "repos/o/r/pulls/1" {
      self.reads += 1;
      if self.failures > 0 {
        self.failures -= 1;
        return (502, json!({}));
      }
      let pull = json!({ "head": { "sha": self.head }, "state": "open", "merged": false });
      if let Some(head) = self.push_after_read.take() {
        self.head = head;
      }
      return (200, pull);
    }
    let checks = if path.contains(HEAD_A) { &self.checks_a } else { &self.checks_b };
    if path.ends_with("/check-runs") {
      (200, json!({ "check_runs": checks }))
    } else if path.ends_with("/status") {
      (200, json!({ "statuses": [] }))
    } else {
      (200, json!({ "workflow_runs": self.runs }))
    }
  }
}

fn check(name: &str, conclusion: Option<&str>) -> Value {
  let status = if conclusion.is_some() { "completed" } else { "in_progress" };
  json!({ "name": name, "status": status, "conclusion": conclusion, "html_url": format!("https://x/{name}") })
}

fn manager_on(
  features: &Arc<charliebot_services::FeatureContext>,
  fake: &Arc<StdMutex<Fake>>,
) -> Arc<TriggerManager> {
  let mut manager = manager_value_over(features);
  let fake = Arc::clone(fake);
  manager.github.run = Arc::new(move |args| {
    let endpoint = args.last().expect("gh api names an endpoint").clone();
    let (status, body) = fake.lock().unwrap().answer(&endpoint);
    let stdout = format!("HTTP/2.0 {status} x\r\n\r\n{body}").into_bytes();
    let output = GhOutput { success: status < 300, stdout, stderr: format!("HTTP {status}") };
    Box::pin(std::future::ready(Ok(output)))
  });
  manager.github.interval = Duration::from_millis(1);
  Arc::new(manager)
}

fn pull_target(repo: &str) -> WatchTarget {
  WatchTarget::GithubTests { repo: repo.to_string(), at: GithubRef::Pull(1) }
}

async fn register(manager: &Arc<TriggerManager>, target: WatchTarget) -> Result<(), String> {
  manager
    .create_trigger(SESSION_ID, 3600, "ci", Some(vec![target]), None, None, true)
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// Polls every millisecond: the shared `wait_until` steps by 20 ms, which puts a test of several waits over the unit
/// test time limit.
async fn poll_until(mut condition: impl FnMut() -> bool, what: &str) {
  let deadline = Instant::now() + Duration::from_secs(20);
  while !condition() {
    assert!(Instant::now() < deadline, "timed out waiting for {what}");
    sleep(Duration::from_millis(1)).await;
  }
}

/// Waits for five more reads of the pull request. A wait that wrongly ended stops reading, so it never gets there; the
/// count also covers two failed reads and the second read that follows a finished list.
async fn let_reads_pass(fake: &Arc<StdMutex<Fake>>) {
  let target = fake.lock().unwrap().reads + 5;
  poll_until(|| fake.lock().unwrap().reads >= target, "more reads").await;
}

async fn one_wake(features: &charliebot_services::FeatureContext) -> String {
  poll_until(|| !scheduled_inputs(features).is_empty(), "the wake").await;
  sleep(Duration::from_millis(10)).await;
  let inputs = scheduled_inputs(features);
  assert_eq!(inputs.len(), 1, "{inputs:?}");
  inputs[0].clone()
}

fn fake_at_head_a() -> Arc<StdMutex<Fake>> {
  Arc::new(StdMutex::new(Fake { head: HEAD_A.to_string(), ..Fake::default() }))
}

#[tokio::test]
async fn the_wake_waits_for_every_test_and_every_workflow_run() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  let fake = fake_at_head_a();
  let manager = manager_on(&features, &fake);
  register(&manager, pull_target("o/r")).await.unwrap();
  let_reads_pass(&fake).await;
  assert!(scheduled_inputs(&features).is_empty(), "an empty list is not finished");

  fake.lock().unwrap().checks_a =
    vec![check("a", Some("success")), check("b", Some("failure")), check("c", None)];
  let_reads_pass(&fake).await;
  assert!(scheduled_inputs(&features).is_empty(), "a running test is not finished");

  {
    let mut fake = fake.lock().unwrap();
    fake.checks_a[2] = check("c", Some("skipped"));
    fake.runs = vec![json!({ "status": "queued" })];
  }
  let_reads_pass(&fake).await;
  assert!(scheduled_inputs(&features).is_empty(), "a queued workflow run is not finished");

  fake.lock().unwrap().runs = vec![json!({ "status": "completed", "conclusion": "failure" })];
  let wake = one_wake(&features).await;
  assert!(wake.contains("| completed]"), "{wake}");
  assert!(wake.contains(&format!("o/r#1 at {HEAD_A}: 1 passed / 1 FAILED / 1 other")), "{wake}");
  assert!(wake.contains("- b https://x/b"), "{wake}");
}

#[tokio::test]
async fn failed_reads_and_a_replaced_head_wake_nobody() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  let fake = fake_at_head_a();
  fake.lock().unwrap().checks_a = vec![check("a", None)];
  fake.lock().unwrap().checks_b = vec![check("b", None)];
  let manager = manager_on(&features, &fake);
  register(&manager, pull_target("o/r")).await.unwrap();
  {
    let mut fake = fake.lock().unwrap();
    fake.failures = 2;
    fake.checks_a = vec![check("a", Some("success"))];
    fake.push_after_read = Some(HEAD_B.to_string());
  }
  let_reads_pass(&fake).await;
  assert!(scheduled_inputs(&features).is_empty(), "the old head's results judge nothing");

  fake.lock().unwrap().checks_b = vec![check("b", Some("success"))];
  let wake = one_wake(&features).await;
  assert!(wake.contains(&format!("o/r#1 at {HEAD_B}: 1 passed / 0 failed")), "{wake}");
}

#[tokio::test]
async fn a_restarted_server_goes_on_waiting_and_wakes_once() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  let fake = fake_at_head_a();
  let manager = manager_on(&features, &fake);
  register(&manager, pull_target("o/r")).await.unwrap();
  stop_waiters(&manager);

  fake.lock().unwrap().checks_a = vec![check("a", Some("success"))];
  manager_on(&features, &fake).recover_pending().await.unwrap();
  one_wake(&features).await;
}

#[tokio::test]
async fn an_unreadable_target_is_refused_with_its_reason() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  let manager = manager_on(&features, &fake_at_head_a());
  let short = WatchTarget::GithubTests {
    repo: "o/r".to_string(),
    at: GithubRef::Commit("abc1234".to_string()),
  };
  assert!(register(&manager, short).await.unwrap_err().contains("40 characters"));
  let unknown = register(&manager, pull_target("o/unknown")).await.unwrap_err();
  assert!(unknown.contains("cannot read o/unknown#1") && unknown.contains("404"), "{unknown}");
}
