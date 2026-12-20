use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;

use super::ci_gate::{
  Expectation, NO_CHECK_RUN, NOT_RUN, ObservedRun, PagedRead, RunsRead, WorkflowJobs, ci_passed_at, join_runs,
  newest_pull_request_runs, read_check_runs, workflow_jobs,
};
use super::delivery::ignored_note;
use super::expectation::{parse_all_checks, parse_pre_merge_checks};
use super::failure_key::failure_details;
use super::job_rerun::Reruns;
use super::junit::{JobFailures, TestId, failing_tests};
use super::main_verdict::{Failed, Finding, Reds, Verdict, classify, failure_names, needs_reread};
use super::post_merge::github_failing_tests_with;
use super::review_gate_tests::git_in;
use super::shared::{parse_commit_messages, pr_text_genre_path};
use super::watch_clock::{RateLimited, WatchClock};
use super::*;
use crate::github_api::{EtagCache, GhOutput};
use serde_json::json;

fn workflow(path: &str, body: &str) -> (String, String) {
  (path.to_string(), body.to_string())
}

/// The `ci.yml` of the gate tests: a `pull_request` and `push` workflow whose jobs register as `rust-test` and `Lint`.
const CI_WORKFLOW: &str = "name: CI\non:\n  pull_request:\n  push:\n    branches:\n      - main\n\
jobs:\n  rust-test: {}\n  lint:\n    name: Lint\n";

#[test]
fn a_removed_line_is_left_out_of_the_added_text() {
  let patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old fictionalmarker\n+new text\n";
  assert_eq!(added_text(patch), "diff --git a/x b/x\n+++ b/x\nnew text\n");
}

#[test]
fn one_commit_supplies_its_subject_and_trimmed_body() {
  let commits = parse_commit_messages("Add the route\n\nExplain the contract.\n\0");
  let text = resolve_pr_text(&commits, &LandOptions::default()).expect("one commit resolves");
  assert_eq!(text.title, "Add the route");
  assert_eq!(text.body, "Explain the contract.");
}

#[test]
fn several_commits_need_both_an_explicit_title_and_body() {
  let commits =
    parse_commit_messages("Add the route\n\nExplain the contract.\n\0Handle errors\n\nName the failure.\n\0");
  let refusal = resolve_pr_text(&commits, &LandOptions::default()).expect_err("two commits need explicit text");
  let refusal = format!("{refusal:#}");
  assert!(refusal.contains("2 commits"), "{refusal}");
  assert!(refusal.contains("--title"), "{refusal}");
  assert!(refusal.contains(&pr_text_genre_path()), "{refusal}");
  let title_only = LandOptions { title: Some("Routing".to_string()), ..LandOptions::default() };
  assert!(resolve_pr_text(&commits, &title_only).is_err());
  let body_only = LandOptions { body: Some("Why.".to_string()), ..LandOptions::default() };
  assert!(resolve_pr_text(&commits, &body_only).is_err());
  let explicit =
    LandOptions { title: Some("Routing".to_string()), body: Some("Why.".to_string()), ..LandOptions::default() };
  assert_eq!(
    resolve_pr_text(&commits, &explicit).expect("explicit text resolves"),
    ResolvedPrText { title: "Routing".to_string(), body: "Why.".to_string() }
  );
}

#[test]
fn explicit_pr_text_replaces_commit_derived_values() {
  let options = LandOptions {
    title: Some("Resolved title".to_string()),
    body: Some("Resolved body".to_string()),
    evidence_dir: None,
    caller_run_token: None,
    review: Default::default(),
    logging_only_confirmed: false,
  };
  let text = resolve_pr_text(&[], &options).expect("explicit values need no commit range");
  assert_eq!(text, ResolvedPrText { title: "Resolved title".to_string(), body: "Resolved body".to_string() });
}

#[test]
fn an_empty_explicit_title_fails_validation() {
  let options = LandOptions { title: Some(" \t\n".to_string()), ..LandOptions::default() };
  assert!(options.validate().is_err());
  assert!(resolve_pr_text(&[], &options).is_err());
}

#[test]
fn an_evidence_directory_that_is_not_a_directory_fails_validation() {
  let dir = tempfile::tempdir().expect("temporary directory is available");
  let missing = LandOptions { evidence_dir: Some(dir.path().join("absent")), ..LandOptions::default() };
  assert!(missing.validate().is_err());
  let present = LandOptions { evidence_dir: Some(dir.path().to_path_buf()), ..LandOptions::default() };
  present.validate().expect("an existing directory passes");
}

#[test]
fn a_missing_commit_title_fails_when_the_range_is_empty() {
  assert!(resolve_pr_text(&[], &LandOptions::default()).is_err());
}

#[test]
fn a_nextest_report_names_each_failing_test_by_its_binary_and_name() {
  let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="3" failures="1" errors="1">
  <testsuite name="charliebot-tasks" tests="3" failures="1" errors="1">
    <testcase name="land::tests::passes" classname="charliebot-tasks" time="0.01"/>
    <testcase name="land::tests::breaks" classname="charliebot-tasks" time="0.02">
      <failure message="assertion failed" type="assert">boom</failure>
    </testcase>
    <testcase name="land::tests::panics" classname="charliebot-tasks::integration" time="0.03">
      <error message="panicked"/>
    </testcase>
  </testsuite>
</testsuites>"#;
  assert_eq!(
    failing_tests(xml).expect("the report parses"),
    [
      TestId {
        binary: "charliebot-tasks".to_string(),
        name: "land::tests::breaks".to_string(),
        detail: "boom".to_string()
      },
      TestId {
        binary: "charliebot-tasks::integration".to_string(),
        name: "land::tests::panics".to_string(),
        detail: "panicked".to_string(),
      },
    ]
  );
}

#[test]
fn a_node_report_names_each_failing_test_by_its_file_and_name() {
  let xml = r#"<testsuites><testsuite name="web/x.test.mjs">
    <testcase name="adds" file="web/x.test.mjs"/>
    <testcase name="subtracts" file="web/x.test.mjs"><failure message="expected 2">x</failure></testcase>
  </testsuite></testsuites>"#;
  assert_eq!(
    failing_tests(xml).expect("the report parses"),
    [TestId { binary: "web/x.test.mjs".to_string(), name: "subtracts".to_string(), detail: "x".to_string() }]
  );
}

#[test]
fn a_failing_testcase_without_a_name_or_binary_and_a_report_that_is_not_xml_are_errors() {
  let unnamed = r#"<testsuites><testcase classname="x"><failure/></testcase></testsuites>"#;
  assert!(failing_tests(unnamed).is_err());
  let unbound = r#"<testsuites><testcase name="t"><failure/></testcase></testsuites>"#;
  assert!(failing_tests(unbound).is_err());
  assert!(failing_tests("<testsuites").is_err());
}

#[test]
fn a_merged_shard_report_names_the_failing_test_of_each_shard() {
  // The shape that dev/integration-selection/merge-junit.mjs writes: one root over the testsuites of every shard.
  let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="2" failures="2" errors="0" skipped="0" time="1.5">
<testsuite name="charliebot-tasks" tests="1" skipped="0" errors="0" failures="1">
    <testcase name="land::tests::breaks" classname="charliebot-tasks" time="0.02">
      <failure message="a">one</failure>
    </testcase>
</testsuite>
<testsuite name="charliebot-web" tests="1" skipped="0" errors="0" failures="1">
    <testcase name="web::tests::breaks" classname="charliebot-web::integration" time="0.02">
      <failure message="b">two</failure>
    </testcase>
</testsuite>
</testsuites>
"#;
  assert_eq!(
    failing_tests(xml).expect("the merged report parses"),
    [
      TestId {
        binary: "charliebot-tasks".to_string(),
        name: "land::tests::breaks".to_string(),
        detail: "one".to_string(),
      },
      TestId {
        binary: "charliebot-web::integration".to_string(),
        name: "web::tests::breaks".to_string(),
        detail: "two".to_string(),
      },
    ]
  );
}

/// The workflow of the node job of integration run 49529210456: its step runs the node tests under `timeout 780`.
const NODE_WORKFLOW: &str = r#"name: Integration
on:
  push:
    branches:
      - main
  pull_request:
jobs:
  node-integration:
    runs-on: ubuntu-latest
    steps:
      - name: Run selected node integration tests
        run: |
          read -r -a files <<< "$NODE_INTEGRATION_FILES"
          timeout 780 node --test \
            --test-reporter=junit --test-reporter-destination="$RUNNER_TEMP/node-junit/selected.xml" \
            "${files[@]}"
"#;

/// The JUnit file that the step wrote before `timeout` stopped it: its root element is open and never closed.
const CUT_OFF_REPORT: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites>
"#;

/// A `gh` runner for one red node job: its `<job>-junit` artifact holds `report`, its job object names the job and its
/// failed step, and its check run holds `annotations`. Each call answers the endpoint the read makes.
fn node_job_gh(
  sha: &str,
  report: &'static str,
  annotations: Value,
) -> impl Fn(Vec<String>) -> std::future::Ready<anyhow::Result<GhOutput>> {
  let job = json!({
    "id": 152488760325u64,
    "name": "node-integration",
    "head_sha": sha,
    "check_run_url": "https://api.github.com/repos/chnlich/charlie-bot/check-runs/152488760325",
    "steps": [
      { "name": "Install selector dependencies", "conclusion": "success" },
      { "name": "Run selected node integration tests", "conclusion": "failure" },
      { "name": "Run poor-network browser suites", "conclusion": "skipped" },
    ],
  });
  move |args: Vec<String>| {
    let output = if args.first().map(String::as_str) == Some("run") {
      let dir = args.iter().position(|arg| arg == "--dir").map(|index| &args[index + 1]).expect("a --dir");
      fs::write(Path::new(dir).join("selected.xml"), report).expect("the report is written");
      GhOutput { success: true, stdout: Vec::new(), stderr: String::new() }
    } else if args.iter().any(|arg| arg.contains("/artifacts?")) {
      http_ok(&json!({ "total_count": 1, "artifacts": [node_junit_artifact()] }))
    } else if args.iter().any(|arg| arg == "repos/chnlich/charlie-bot/actions/jobs/152488760325") {
      http_ok(&job)
    } else if args.iter().any(|arg| arg.contains("/annotations?")) {
      http_ok(&annotations)
    } else {
      panic!("the read made an unexpected gh call: {args:?}")
    };
    std::future::ready(Ok(output))
  }
}

/// A REST answer of `gh api -i`: a 200 status line, the headers, and the JSON body.
fn http_ok(body: &Value) -> GhOutput {
  let stdout = format!("HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n{body}").into_bytes();
  GhOutput { success: true, stdout, stderr: String::new() }
}

/// The red node job of integration run 49529210456, whose workflow run is 49529210456.
fn node_job_run() -> ObservedRun {
  ObservedRun {
    name: "node-integration".to_string(),
    conclusion: Some("failure".to_string()),
    url: Some("https://github.com/chnlich/charlie-bot/actions/runs/49529210456/job/152488760325".to_string()),
    completed_at: Some("2026-12-15T11:41:32Z".to_string()),
    event: Some("push".to_string()),
    run_conclusion: None,
    run_id: Some(49529210456),
    jobs_url: Some("https://api.github.com/repos/chnlich/charlie-bot/actions/runs/49529210456/jobs".to_string()),
    queued: false,
    started_at: None,
    rerun: false,
    id: 152488760325,
  }
}

/// The repository's artifact that the node job's run uploaded as its JUnit report.
fn node_junit_artifact() -> Value {
  json!({ "name": "node-integration-junit", "workflow_run": { "id": 49529210456u64 } })
}

/// A repository whose commit holds `NODE_WORKFLOW`, and the commit's sha.
fn node_workflow_repo() -> (tempfile::TempDir, String) {
  let root = tempfile::tempdir().unwrap();
  git_in(root.path(), &["init", "--quiet"]);
  fs::create_dir_all(root.path().join(".github/workflows")).unwrap();
  fs::write(root.path().join(".github/workflows/integration.yml"), NODE_WORKFLOW).unwrap();
  git_in(root.path(), &["add", "."]);
  git_in(root.path(), &["commit", "--quiet", "-m", "synthetic workflow"]);
  let sha = git_in(root.path(), &["rev-parse", "HEAD"]);
  (root, sha)
}

/// A step that `timeout` stopped leaves the failure annotation that GitHub writes for exit status 124 on its job.
fn exit_124_annotations() -> Value {
  json!([{
    "annotation_level": "failure",
    "message": "Process completed with exit code 124.",
    "path": ".github",
    "start_line": 152,
  }])
}

/// A report that a step's time limit cut off is no error: the verdict names the step and its limit, and the report
/// names no test.
#[tokio::test]
async fn a_report_cut_off_at_its_step_time_limit_names_the_step_and_limit() {
  let (root, sha) = node_workflow_repo();
  let gh = node_job_gh(&sha, CUT_OFF_REPORT, exit_124_annotations());
  let found = github_failing_tests_with(&gh, root.path(), "chnlich/charlie-bot", &node_job_run())
    .await
    .expect("the report is read");
  assert_eq!(
    found,
    Some(JobFailures::CutOff(
      "step \"Run selected node integration tests\" hit its 780 s time limit; its JUnit report is cut off".to_string()
    ))
  );
}

/// A report that is not XML for another reason stays an error: the step did not exit 124.
#[tokio::test]
async fn a_report_that_is_not_xml_without_a_time_limit_exit_stays_an_error() {
  let (root, sha) = node_workflow_repo();
  let gh = node_job_gh(&sha, CUT_OFF_REPORT, json!([]));
  let error = github_failing_tests_with(&gh, root.path(), "chnlich/charlie-bot", &node_job_run())
    .await
    .expect_err("a report that is not XML is an error");
  assert!(format!("{error:#}").contains("a JUnit report is not XML"), "{error:#}");
}

/// The refusal of `gh api -i` by the primary rate limit: a 403 whose quota is spent until the epoch second `reset`.
fn limited_reply(reset: i64) -> GhOutput {
  let stdout = format!(
    "HTTP/2.0 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {reset}\r\n\r\n\
     {{\"message\":\"API rate limit exceeded\"}}"
  )
  .into_bytes();
  GhOutput { success: false, stdout, stderr: "gh: API rate limit exceeded (HTTP 403)".to_string() }
}

/// A JUnit listing that GitHub's rate limit refuses names the report and the reset that lifts the limit, so the watch
/// waits for the reset instead of ending the landing.
#[tokio::test]
async fn a_junit_listing_the_rate_limit_refuses_names_the_report_and_its_reset() {
  let (root, _sha) = node_workflow_repo();
  let gh = |args: Vec<String>| {
    let output = if args.iter().any(|arg| arg.contains("/artifacts?")) {
      limited_reply(1_795_719_077)
    } else {
      panic!("the read made an unexpected gh call: {args:?}")
    };
    std::future::ready(Ok::<GhOutput, anyhow::Error>(output))
  };
  let error = github_failing_tests_with(&gh, root.path(), "chnlich/charlie-bot", &node_job_run())
    .await
    .expect_err("a refused listing is no read of the report");
  assert!(format!("{error:#}").contains("2026-11-26T18:51:17Z"), "{error:#}");
}

/// A JUnit download that GitHub's rate limit refuses names the report and the reset of the core limit, which
/// `/rate_limit` names while the limit holds.
#[tokio::test]
async fn a_junit_download_the_rate_limit_refuses_names_the_report_and_the_core_reset() {
  let (root, _sha) = node_workflow_repo();
  let gh = |args: Vec<String>| {
    let output = if args.first().map(String::as_str) == Some("run") {
      GhOutput { success: false, stdout: Vec::new(), stderr: "HTTP 403: API rate limit exceeded".to_string() }
    } else if args.iter().any(|arg| arg.contains("/artifacts?")) {
      http_ok(&json!({ "total_count": 1, "artifacts": [node_junit_artifact()] }))
    } else if args.iter().any(|arg| arg == "rate_limit") {
      http_ok(&json!({ "resources": { "core": { "reset": 1_795_719_077 } } }))
    } else {
      panic!("the read made an unexpected gh call: {args:?}")
    };
    std::future::ready(Ok::<GhOutput, anyhow::Error>(output))
  };
  let error = github_failing_tests_with(&gh, root.path(), "chnlich/charlie-bot", &node_job_run())
    .await
    .expect_err("a refused download is no read of the report");
  assert!(format!("{error:#}").contains("2026-11-26T18:51:17Z"), "{error:#}");
}

/// A time-limit lookup that GitHub's rate limit refuses is the `RateLimited` error, not a parse error that ends the
/// landing: the watch waits for the reset and reads the report again.
#[tokio::test]
async fn a_time_limit_lookup_the_rate_limit_refuses_is_the_rate_limited_error() {
  let (root, sha) = node_workflow_repo();
  let answered = node_job_gh(&sha, CUT_OFF_REPORT, exit_124_annotations());
  let gh = |args: Vec<String>| {
    if args.iter().any(|arg| arg.contains("/annotations?")) {
      std::future::ready(Ok::<GhOutput, anyhow::Error>(limited_reply(1_795_719_077)))
    } else {
      answered(args)
    }
  };
  let error = github_failing_tests_with(&gh, root.path(), "chnlich/charlie-bot", &node_job_run())
    .await
    .expect_err("a refused lookup is no read of the report");
  assert!(error.downcast_ref::<RateLimited>().is_some(), "{error:#}");
}

/// The report read of a run asks that run's own artifact list once, and finds no report when the run uploaded none.
#[tokio::test]
async fn a_run_that_uploaded_no_report_is_read_through_its_own_artifact_list_once() {
  let (root, _sha) = node_workflow_repo();
  let endpoints = RefCell::new(Vec::new());
  let gh = |args: Vec<String>| {
    let output = if args.iter().any(|arg| arg.contains("/artifacts?")) {
      endpoints.borrow_mut().push(args.last().cloned().unwrap_or_default());
      http_ok(&json!({ "total_count": 0, "artifacts": [] }))
    } else {
      panic!("the read made an unexpected gh call: {args:?}")
    };
    std::future::ready(Ok::<GhOutput, anyhow::Error>(output))
  };
  let found = github_failing_tests_with(&gh, root.path(), "chnlich/charlie-bot", &node_job_run())
    .await
    .expect("the listing is read");
  assert_eq!(found, None);
  assert_eq!(
    endpoints.into_inner(),
    vec![
      "repos/chnlich/charlie-bot/actions/runs/49529210456/artifacts?name=node-integration-junit&per_page=100&page=1"
    ],
  );
}

/// Reads a sha's check runs through a scripted `gh` that answers one page per call. Returns the read and the endpoint
/// of each call.
async fn read_pages(pages: Vec<Vec<Value>>) -> (PagedRead, Vec<String>) {
  let replies = RefCell::new(VecDeque::from(pages));
  let endpoints = RefCell::new(Vec::new());
  let run = |args: Vec<String>| {
    endpoints.borrow_mut().push(args.last().cloned().unwrap_or_default());
    let page = replies.borrow_mut().pop_front().expect("the script has a page for each call");
    let total = page.len();
    let body = json!({ "total_count": total, "check_runs": page }).to_string();
    let stdout = format!("HTTP/2.0 200 OK\r\n\r\n{body}").into_bytes();
    std::future::ready(Ok::<GhOutput, anyhow::Error>(GhOutput { success: true, stdout, stderr: String::new() }))
  };
  let read = read_check_runs(&run, &EtagCache::default(), "acme/widgets", "abc123").await.expect("the pages read");
  (read, endpoints.into_inner())
}

#[tokio::test]
async fn required_checks_on_a_second_page_count() {
  let full_page: Vec<Value> = (0..100).map(|index| json!({ "name": format!("other-{index}") })).collect();
  let second_page = vec![json!({ "name": "rust-test" }), json!({ "name": "Lint" })];
  let (read, endpoints) = read_pages(vec![full_page, second_page]).await;
  assert_eq!(
    endpoints,
    [
      "repos/acme/widgets/commits/abc123/check-runs?per_page=100&page=1",
      "repos/acme/widgets/commits/abc123/check-runs?per_page=100&page=2",
    ]
  );
  let PagedRead::Items(items) = read else { panic!("no rate limit was answered") };
  assert_eq!(items.len(), 102);
  assert_eq!(items.last().and_then(|item| item.get("name")), Some(&json!("Lint")));
}

#[test]
fn a_check_run_list_names_the_last_completed_time_as_the_pass_time() {
  let check_runs = [
    json!({ "name": "a", "status": "completed", "conclusion": "success", "completed_at": "2026-11-10T03:00:00Z" }),
    json!({ "name": "b", "status": "completed", "conclusion": "success", "completed_at": "2026-11-10T03:04:00Z" }),
    json!({ "name": "c", "status": "in_progress" }),
  ];
  assert_eq!(ci_passed_at(&check_runs), Some("2026-11-10T03:04:00Z".to_string()));
}

#[test]
fn a_workflow_declares_its_events_and_the_names_of_its_jobs() {
  let workflows = [
    workflow(".github/workflows/ci.yml", CI_WORKFLOW),
    workflow(
      ".github/workflows/docs.yml",
      "name: Docs\non:\n  pull_request:\n    paths:\n      - 'docs/**'\njobs:\n  docs: {}\n",
    ),
    workflow(
      ".github/workflows/nightly.yml",
      "name: Nightly\non:\n  schedule:\n    - cron: '0 3 * * *'\njobs:\n  nightly: {}\n",
    ),
    workflow(".github/workflows/triage.yml", "name: Triage\non: [push, workflow_dispatch]\njobs: {}\n"),
    workflow(".github/workflows/legacy.yml", "name: Legacy\ntriggers: [push]\njobs: {}\n"),
  ];
  let found = workflow_jobs(&workflows).expect("the workflows parse");
  let shape: Vec<(&str, Vec<&str>)> = found
    .iter()
    .map(|workflow| (workflow.path.as_str(), workflow.events.iter().map(String::as_str).collect()))
    .collect();
  assert_eq!(
    shape,
    [
      (".github/workflows/ci.yml", vec!["pull_request", "push"]),
      (".github/workflows/docs.yml", vec!["pull_request"]),
      (".github/workflows/legacy.yml", Vec::new()),
      (".github/workflows/nightly.yml", vec!["schedule"]),
      (".github/workflows/triage.yml", vec!["push", "workflow_dispatch"]),
    ]
  );
  // A job registers under its `name` when it sets one, and under its key otherwise.
  assert_eq!(found[0].jobs, ["rust-test", "Lint"]);
}

#[test]
fn a_workflow_that_does_not_parse_fails_the_gate_instead_of_dropping_out() {
  let broken = [workflow(".github/workflows/ci.yml", "on: [pull_request\n")];
  assert!(workflow_jobs(&broken).is_err());
}

#[test]
fn a_required_check_must_be_the_job_of_a_pull_request_workflow() {
  let workflows = workflow_jobs(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW)]).expect("the workflow parses");
  let expectation = Expectation::of(&["rust-test".to_string(), "Lint".to_string()], &workflows).expect("both run");
  let run = |name: &str, event: &str| ObservedRun {
    name: name.to_string(),
    conclusion: Some("success".to_string()),
    url: None,
    completed_at: None,
    event: Some(event.to_string()),
    run_conclusion: None,
    run_id: None,
    jobs_url: None,
    queued: false,
    started_at: None,
    rerun: false,
    id: 0,
  };
  // After a merge each required check waits for its push run, and the push run that is missing is named. A pull_request
  // run of the commit can no longer arrive, so none is waited for.
  let runs = [run("rust-test", "pull_request"), run("Lint", "push")];
  assert_eq!(expectation.missing(&runs), ["rust-test (push)"]);
  assert!(Expectation::of(&["codecov".to_string()], &workflows).is_err());
}

#[test]
fn main_red_checks_ignore_jobs_that_only_run_on_pull_requests() {
  let workflows = workflow_jobs(&[
    workflow(".github/workflows/ci.yml", CI_WORKFLOW),
    workflow(".github/workflows/key.yml", "on:\n  pull_request:\njobs:\n  key-file-growth: {}\n"),
  ])
  .expect("the workflows parse");
  let expectation =
    Expectation::of(&["key-file-growth".to_string()], &workflows).expect("the check runs on pull requests");
  let run = ObservedRun {
    id: 1,
    name: "key-file-growth".to_string(),
    conclusion: Some("failure".to_string()),
    url: None,
    completed_at: None,
    event: Some("pull_request".to_string()),
    run_conclusion: None,
    run_id: None,
    jobs_url: None,
    queued: false,
    started_at: None,
    rerun: false,
  };
  assert_eq!(expectation.red(std::slice::from_ref(&run)).len(), 1, "the pull request head has a red run");
  assert!(expectation.red_on_main(&[run]).is_empty(), "main does not expect this pull-request-only check");
}

/// A pull request run that a newer head or a merge cancelled holds no verdict: it is no red, whether its job or its whole
/// workflow run says so, and it is no run of its check. A cancelled push run is not superseded and stays red.
#[test]
fn a_cancelled_pull_request_run_is_superseded_and_not_red() {
  let workflows = workflow_jobs(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW)]).expect("the workflow parses");
  let expectation =
    Expectation::of(&["rust-test".to_string()], &workflows).expect("rust-test runs on push and pull_request");
  let run = |event: &str, conclusion: &str| ObservedRun {
    id: 1,
    name: "rust-test".to_string(),
    conclusion: Some(conclusion.to_string()),
    url: None,
    completed_at: None,
    event: Some(event.to_string()),
    run_conclusion: None,
    run_id: None,
    jobs_url: None,
    queued: false,
    started_at: None,
    rerun: false,
  };
  // A job that had failed before its workflow run was cancelled is superseded with the run: its artifact is not read.
  let finished = ObservedRun { run_conclusion: Some("cancelled".to_string()), ..run("pull_request", "failure") };
  assert!(expectation.red(std::slice::from_ref(&finished)).is_empty());
  let cancelled = [run("pull_request", "cancelled"), run("push", "success")];
  assert!(expectation.missing(&cancelled).is_empty());
  assert!(expectation.red(&cancelled).is_empty());
  assert_eq!(expectation.red(&[run("push", "cancelled")]).len(), 1);
}

/// The newest pull_request run of a check is kept, and it is marked a rerun only when an older pull_request run of that
/// check ran on the commit. A push run of the same check is never dropped or marked.
#[test]
fn a_newest_pull_request_run_is_a_rerun_only_when_an_older_run_of_its_check_ran() {
  let run = |name: &str, event: &str, id: i64| ObservedRun {
    id,
    name: name.to_string(),
    conclusion: Some("cancelled".to_string()),
    url: None,
    completed_at: None,
    event: Some(event.to_string()),
    run_conclusion: None,
    run_id: None,
    jobs_url: None,
    queued: false,
    started_at: None,
    rerun: false,
  };
  let kept = newest_pull_request_runs(vec![
    run("rust-test", "pull_request", 1),
    run("rust-test", "pull_request", 2),
    run("Lint", "pull_request", 3),
    run("rust-test", "push", 1),
  ]);
  let kept_run = |name: &str, event: &str| {
    let found = kept.iter().find(|run| run.name == name && run.event.as_deref() == Some(event));
    found.map(|run| (run.id, run.rerun))
  };
  assert_eq!(kept.len(), 3, "the older pull_request run of rust-test is dropped");
  assert_eq!(kept_run("rust-test", "pull_request"), Some((2, true)));
  assert_eq!(kept_run("Lint", "pull_request"), Some((3, false)));
  assert_eq!(kept_run("rust-test", "push"), Some((1, false)));
}

/// A pull request run from a closed event remains visible to the head gate, but its skipped job leaves no landed row.
/// The cancelled and closed runs beside the push row of the merged commit leave only the push row in its record.
#[tokio::test]
async fn a_merged_head_records_only_the_runs_that_really_ran() {
  let checks = json!({ "check_runs": [
    { "id": 31, "name": "rust-test", "status": "completed", "conclusion": "cancelled", "completed_at": "2026-12-16T01:03:14Z",
      "html_url": "https://runs/cancelled", "check_suite": { "id": 11 } },
    { "id": 32, "name": "rust-test", "status": "completed", "conclusion": "skipped", "completed_at": "2026-12-16T01:03:15Z",
      "html_url": "https://runs/closed", "check_suite": { "id": 12 } },
    { "id": 33, "name": "rust-test", "status": "completed", "conclusion": "success", "completed_at": "2026-12-16T01:20:00Z",
      "html_url": "https://runs/push", "check_suite": { "id": 13 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 100, "check_suite_id": 11, "event": "pull_request", "conclusion": "cancelled",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/100/jobs" },
    { "id": 101, "check_suite_id": 12, "event": "pull_request", "conclusion": "skipped",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/101/jobs" },
    { "id": 102, "check_suite_id": 13, "event": "push", "conclusion": "success",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/102/jobs" },
  ] });
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "abc123", &[]).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let workflows = workflow_jobs(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW)]).expect("the workflow parses");
  let expectation =
    Expectation::of(&["rust-test".to_string()], &workflows).expect("rust-test runs on push and pull_request");
  assert!(expectation.missing(&observed).is_empty(), "the push run holds the commit");
  let filled = expectation.with_not_run(&observed);
  let landed =
    post_merge::with_checks(record(STATE_LANDED, "abc123", "2026-12-16T01:00:00Z", 0), STATE_LANDED, &filled);
  let rows: Vec<(&str, Option<&str>)> =
    landed.checks.iter().map(|row| (row.name.as_str(), row.conclusion.as_deref())).collect();
  assert_eq!(rows, [("rust-test", Some("success"))]);
  assert!(!needs_reread(&landed));
}

/// A pull request closed and reopened on one head: the earlier close's skipped job leaves no row, so the reopened run's
/// row is the only pull_request row of the check. Its closed run is named by no row.
#[tokio::test]
async fn a_pull_request_closed_and_reopened_on_one_head_is_judged_by_the_reopened_run() {
  let checks = json!({ "check_runs": [
    { "id": 31, "name": "rust-test", "status": "completed", "conclusion": "skipped", "completed_at": "2026-12-16T01:03:15Z",
      "check_suite": { "id": 12 } },
    { "id": 32, "name": "rust-test", "status": "completed", "conclusion": "success", "completed_at": "2026-12-16T01:30:00Z",
      "html_url": "https://runs/reopened", "check_suite": { "id": 14 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 101, "check_suite_id": 12, "event": "pull_request", "conclusion": "skipped",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/101/jobs" },
    { "id": 103, "check_suite_id": 14, "event": "pull_request", "conclusion": "success",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/103/jobs" },
  ] });
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "abc123", &[]).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let joined: Vec<(&str, Option<&str>, Option<i64>)> =
    observed.iter().map(|run| (run.name.as_str(), run.conclusion.as_deref(), run.run_id)).collect();
  assert_eq!(joined, [("rust-test", Some("success"), Some(103))]);
}

/// A job that a normal pull request run skips through its own condition stays a green row. Its workflow run concluded
/// success, since another job ran, so the run is no closed event's run and the join keeps the row.
#[tokio::test]
async fn a_job_a_normal_pull_request_run_skips_stays_a_green_row() {
  let checks = json!({ "check_runs": [
    { "id": 41, "name": "rust-test", "status": "completed", "conclusion": "skipped", "completed_at": "2026-12-16T01:30:00Z",
      "html_url": "https://runs/skipped", "check_suite": { "id": 15 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 104, "check_suite_id": 15, "event": "pull_request", "conclusion": "success",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/104/jobs" },
  ] });
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "abc123", &[]).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let workflows = workflow_jobs(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW)]).expect("the workflow parses");
  let expectation =
    Expectation::of(&["rust-test".to_string()], &workflows).expect("rust-test runs on push and pull_request");
  assert!(expectation.red(&observed).is_empty());
  let landed =
    post_merge::with_checks(record(STATE_LANDED, "abc123", "2026-12-16T01:00:00Z", 0), STATE_LANDED, &observed);
  let rows: Vec<(&str, Option<&str>)> =
    landed.checks.iter().map(|row| (row.name.as_str(), row.conclusion.as_deref())).collect();
  assert_eq!(rows, [("rust-test", Some("skipped"))]);
  assert!(!needs_reread(&landed));
}

/// A required check that runs only on pull requests, and that a merge cancelled, is recorded as not run: the row passes
/// nothing and fails nothing, so the landing needs no re-read for it. The watch waits for a run still going, and does
/// not wait for a run that never came.
#[test]
fn a_pull_request_only_check_the_merge_cancelled_is_recorded_as_not_run() {
  let size =
    workflow(".github/workflows/size.yml", "on: pull_request\njobs:\n  key-file-growth:\n    runs-on: ubuntu\n");
  let workflows =
    workflow_jobs(&[workflow(".github/workflows/ci.yml", CI_WORKFLOW), size]).expect("the workflows parse");
  let expectation = Expectation::of(&["key-file-growth".to_string()], &workflows).expect("runs on pull_request");
  let pull_request_run = |conclusion: Option<&str>| ObservedRun {
    id: 1,
    name: "key-file-growth".to_string(),
    conclusion: conclusion.map(str::to_string),
    url: None,
    completed_at: None,
    event: Some("pull_request".to_string()),
    run_conclusion: Some("cancelled".to_string()),
    run_id: None,
    jobs_url: None,
    queued: false,
    started_at: None,
    rerun: false,
  };
  let cancelled = [pull_request_run(Some("cancelled"))];
  let filled = expectation.with_not_run(&cancelled);
  assert!(expectation.missing(&filled).is_empty(), "no push run is waited for");
  assert!(expectation.red(&filled).is_empty());
  let rows: Vec<Option<&str>> = filled.iter().map(|run| run.conclusion.as_deref()).collect();
  assert_eq!(rows, [Some("cancelled"), Some(NOT_RUN)]);
  let landed =
    post_merge::with_checks(record(STATE_LANDED, "abc123", "2026-12-16T01:00:00Z", 0), STATE_LANDED, &filled);
  assert!(!needs_reread(&landed), "a check that did not run is no failure");
  // A run that its workflow has not cancelled is still going: the watch waits for it, and no row stands in for it.
  let still_going = [ObservedRun { run_conclusion: None, ..pull_request_run(None) }];
  assert_eq!(expectation.with_not_run(&still_going).len(), 1, "a run still going is not replaced by a not-run row");
  assert!(expectation.running(&expectation.with_not_run(&still_going)));
}

/// The job of a pull_request workflow that no required check names: the screenshots status job. Its pull request run
/// writes or defers the `charliebot/screenshots` status, and its push run on main requires that status for a change that
/// needs it. Neither the landing's CI wait nor the release gate waits for it.
const STATUS_JOBS: [&str; 1] = ["screenshots-status"];

/// The dependency jobs of the required aggregates: no required check names them, because each aggregate merges or
/// gates on their results and fails unless they succeeded (see the tests below). A cancelled one is rerun for its
/// aggregate by `job_rerun`.
const DEPENDENCY_JOBS: [&str; 3] = ["rust-integration-shard", "node-integration-selected", "node-integration-support"];

/// The required list is the job list of the pull_request workflows, except the status and dependency jobs: a job added
/// to one of them is required, and a required check no pull_request workflow runs is refused.
#[test]
fn the_required_list_names_the_job_of_each_pull_request_workflow() {
  let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../.github/workflows");
  let mut workflows = Vec::new();
  for entry in std::fs::read_dir(dir).expect("the workflows directory reads") {
    let path = entry.expect("the entry reads").path();
    let content = std::fs::read_to_string(&path).expect("the workflow reads");
    workflows.push((format!(".github/workflows/{}", path.file_name().unwrap().to_string_lossy()), content));
  }
  let mut jobs: Vec<String> = workflow_jobs(&workflows)
    .expect("the workflows parse")
    .into_iter()
    .filter(|workflow| workflow.events.iter().any(|event| event == "pull_request"))
    .flat_map(|workflow| workflow.jobs)
    .filter(|job| !STATUS_JOBS.contains(&job.as_str()) && !DEPENDENCY_JOBS.contains(&job.as_str()))
    .collect();
  jobs.sort();
  let mut required =
    parse_all_checks(include_str!("../../../../../../dev/required-checks.txt")).expect("the required list parses");
  required.sort();
  assert_eq!(required, jobs);
  assert_eq!(required.len(), 8);
  // A squash merge reaches main with no pull_request run, so each required check also runs on a push to main.
  let all = workflow_jobs(&workflows).expect("the workflows parse");
  let events_of = |name: &str| -> Vec<&str> {
    all
      .iter()
      .filter(|workflow| workflow.jobs.iter().any(|job| job == name))
      .flat_map(|workflow| workflow.events.iter().map(String::as_str))
      .collect()
  };
  for name in &required {
    let events = events_of(name);
    assert!(events.contains(&"push") && events.contains(&"pull_request"), "{name} runs on {events:?}");
  }
  for name in STATUS_JOBS {
    let events = events_of(name);
    assert_eq!(events, ["pull_request", "push"], "{name} runs on {events:?}");
  }
  for name in DEPENDENCY_JOBS {
    let events = events_of(name);
    assert!(events.contains(&"push") && events.contains(&"pull_request"), "{name} runs on {events:?}");
  }
}

/// The required `rust-integration` job waits for the shard job in `needs` and runs under `always()`. A shard that
/// failed or was cancelled then fails the job; a job that a failed need skips would count as green.
#[test]
fn the_required_integration_job_waits_for_the_shards_and_runs_after_a_failed_one() {
  let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../.github/workflows/integration.yml");
  let content = std::fs::read_to_string(path).expect("the integration workflow reads");
  let doc: serde_yaml::Value = serde_yaml::from_str(&content).expect("the integration workflow parses");
  let job = &doc["jobs"]["rust-integration"];
  assert_eq!(job["needs"].as_str(), Some("rust-integration-shard"));
  let condition = job["if"].as_str().unwrap_or_default();
  assert!(condition.contains("always()"), "rust-integration has no always(): {condition}");
}

/// The required `node-integration` job waits for both split jobs in `needs` and runs under `always()`, for the same
/// reason as `rust-integration`.
#[test]
fn the_required_node_job_waits_for_the_split_jobs_and_runs_after_a_failed_one() {
  let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../.github/workflows/integration.yml");
  let content = std::fs::read_to_string(path).expect("the integration workflow reads");
  let doc: serde_yaml::Value = serde_yaml::from_str(&content).expect("the integration workflow parses");
  let job = &doc["jobs"]["node-integration"];
  let needs: Vec<&str> = job["needs"]
    .as_sequence()
    .expect("node-integration needs is a list")
    .iter()
    .map(|need| need.as_str().expect("a needs entry is a job key"))
    .collect();
  assert_eq!(needs, ["node-integration-selected", "node-integration-support"]);
  let condition = job["if"].as_str().unwrap_or_default();
  assert!(condition.contains("always()"), "node-integration has no always(): {condition}");
}

/// The gate's dependency closure reads the real workflows: the required aggregates `need` the shard and split jobs, so
/// a cancelled one is rerun for its aggregate; no other job is a dependency.
#[test]
fn the_gate_reads_the_needs_of_the_required_aggregates() {
  let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../.github/workflows");
  let mut workflows = Vec::new();
  for entry in std::fs::read_dir(dir).expect("the workflows directory reads") {
    let path = entry.expect("the entry reads").path();
    let content = std::fs::read_to_string(&path).expect("the workflow reads");
    workflows.push((format!(".github/workflows/{}", path.file_name().unwrap().to_string_lossy()), content));
  }
  let jobs = workflow_jobs(&workflows).expect("the workflows parse");
  let required = parse_pre_merge_checks(include_str!("../../../../../../dev/required-checks.txt"))
    .expect("the required list parses");
  let expectation = Expectation::of(&required, &jobs).expect("the required checks run on landing events");
  for (check, dep) in [
    ("rust-integration", "rust-integration-shard"),
    ("rust-integration", "rust-integration-shard (2)"),
    ("node-integration", "node-integration-selected"),
    ("node-integration", "node-integration-support"),
  ] {
    assert!(expectation.depends_on(check, dep), "{check} does not depend on {dep}");
  }
  for name in ["rust-integration", "node-integration", "rust-test", "contract-check"] {
    assert!(!expectation.is_dependency(name), "{name} is no dependency");
  }
}

/// The `release-only` marker of a required-checks line splits the checks the landing waits for from the ones only the
/// release gate reads.
#[test]
fn the_required_list_marks_checks_release_only() {
  let text = "# a comment\n\n  frontend-test  \nrust-integration   release-only\n";
  assert_eq!(parse_pre_merge_checks(text).expect("the list parses"), ["frontend-test"]);
  assert_eq!(parse_all_checks(text).expect("the list parses"), ["frontend-test", "rust-integration"]);
}

/// A bare `release-only` names no check, and `release-only` as the first field marks nothing.
#[test]
fn a_bare_release_only_line_is_refused() {
  for text in ["release-only\n", "  release-only  \n", "release-only release-only\n"] {
    assert!(parse_pre_merge_checks(text).is_err(), "{text:?}");
    assert!(parse_all_checks(text).is_err(), "{text:?}");
  }
}

/// A line that is not a check name or a name with the `release-only` marker is refused with the line named.
#[test]
fn a_malformed_required_line_is_refused_naming_the_line() {
  for text in ["rust-test nightly\n", "rust-test release-only extra\n", "a b c\n"] {
    let error = parse_all_checks(text).expect_err("a malformed line is refused");
    assert!(format!("{error:#}").contains(text.trim()), "the error names the line: {error:#}");
  }
}

fn record(state: &str, sha: &str, head_pushed_at: &str, rebase_retries: i64) -> LandingRecord {
  LandingRecord {
    approved_sha: None,
    state: state.to_string(),
    repo: "owner/repo".to_string(),
    base: "main".to_string(),
    sha: sha.to_string(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: Some(head_pushed_at.to_string()),
    ci_passed_at: None,
    pushed_at: None,
    rebase_retries,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: None,
  }
}

#[test]
fn a_landing_error_names_main_only_when_the_write_reached_it() {
  let head = record(STATE_LANDING_ERROR, &"a".repeat(40), "2026-11-10T01:00:00Z", 0);
  assert!(!names_landed_commit(&head), "a pre-write error names no landed commit");

  let written = LandingRecord { pushed_at: Some("2026-11-10T02:00:00Z".to_string()), ..head };
  assert!(names_landed_commit(&written), "a post-write error names the commit on main");
}

#[test]
fn a_rebase_that_rewrote_the_head_restarts_both_clocks_and_counts_a_retry() {
  let prev = record(STATE_WAITING, "a".repeat(40).as_str(), "2026-11-10T01:00:00Z", 2);
  // The same head sha keeps the previous round's push time and retry count.
  let sha = "a".repeat(40);
  assert_eq!(carried_pushed_at(Some(&prev), &sha, "2026-11-10T02:00:00Z"), Some("2026-11-10T01:00:00Z".to_string()));
  // A rebase's rewrite starts both clocks again and counts one retry; the caller asks only
  // about a rebase that rewrote the head, so a round without one never reaches the question.
  let new_sha = "b".repeat(40);
  assert_eq!(
    carried_pushed_at(Some(&prev), &new_sha, "2026-11-10T02:00:00Z"),
    Some("2026-11-10T02:00:00Z".to_string())
  );
  assert!(rewrite_counts_as_retry(Some(&prev), true));
  // The first rebase of a task without a previous round is the initial base, not a retry.
  assert!(!rewrite_counts_as_retry(None, true));
  // A terminal record is dropped before this point, but a fresh round over one keeps its retries.
  let landed = record(STATE_LANDED, new_sha.as_str(), "2026-11-10T01:30:00Z", 3);
  assert_eq!(
    carried_pushed_at(Some(&landed), new_sha.as_str(), "2026-11-10T04:00:00Z"),
    Some("2026-11-10T01:30:00Z".to_string())
  );
}

#[test]
fn push_rejections_split_a_verified_move_from_the_terminal_classes() {
  // Repository rules keep their pr-merge-required answer.
  assert_eq!(
    push_rejection_kind("remote: error: GH013: Repository rule violations found for refs/heads/main"),
    PushRejection::RepositoryRules
  );
  assert_eq!(
    push_rejection_kind("! [remote rejected] main -> main (repository rules prohibit push)"),
    PushRejection::RepositoryRules
  );
  // Only git's own report of a stale remote tip classifies as a possible base move.
  assert_eq!(
    push_rejection_kind(
      "To github.com:owner/repo.git\n ! [rejected] abc123 -> main (non-fast-forward)\nerror: failed to push some refs"
    ),
    PushRejection::NonFastForward
  );
  assert_eq!(
    push_rejection_kind(
      "To github.com:owner/repo.git\n ! [rejected] abc123 -> main (fetch first)\nerror: failed to push some refs"
    ),
    PushRejection::NonFastForward
  );
  // A lease check that found the ref already moved names the same possible base move.
  assert_eq!(
    push_rejection_kind(
      "remote: error: cannot lock ref 'refs/heads/main': is at 1111111 but expected 2222222\n\
         To https://github.com/owner/repo.git\n ! [remote rejected] abc123 -> main (cannot lock ref)\n\
         error: failed to push some refs"
    ),
    PushRejection::NonFastForward
  );
  // A hook refusal, an SSH reset, a timeout and an auth error each carry their own class.
  let hook = "pre-push: push to dev is restricted; use merge_to_dev.sh <branch>\n\
                error: failed to push some refs to 'gitee.com:owner/repo.git'";
  assert_eq!(push_rejection_kind(hook), PushRejection::Refused);
  assert_eq!(
    push_rejection_kind(
      "remote: push to main is restricted; use merge_to_dev.sh <branch>\nTo ../origin.git\n\
         ! [remote rejected] abc123 -> main (pre-receive hook declined)\n\
         error: failed to push some refs to '../origin.git'"
    ),
    PushRejection::Refused
  );
  // A ref-lock failure without the lease wording is a local or hook lock conflict, not a move.
  assert_eq!(
    push_rejection_kind(
      "remote: error: cannot lock ref 'refs/heads/main': Unable to create 'refs/heads/main.lock': File exists"
    ),
    PushRejection::Refused
  );
  assert_eq!(
    push_rejection_kind(
      "kex_exchange_identification: read: Connection reset by peer\nfatal: Could not read from remote repository."
    ),
    PushRejection::Transport
  );
  assert_eq!(push_rejection_kind("git push timed out after 120.0s"), PushRejection::Timeout);
  assert_eq!(
    push_rejection_kind("ssh: connect to host gitee.com port 22: Connection timed out"),
    PushRejection::Timeout
  );
  assert_eq!(
    push_rejection_kind("git@gitee.com: Permission denied (publickey).\nfatal: Could not read from remote repository."),
    PushRejection::Auth
  );
}

#[test]
fn landing_states_carry_distinct_exit_codes_with_the_landings_at_zero() {
  let states = [
    (STATE_LANDED, 0),
    (STATE_LANDED_NO_CI, 0),
    (STATE_APPROVED_NOT_LANDED, 0),
    (STATE_WAITING, 8),
    (STATE_REBASE_CONFLICT, 3),
    (STATE_CI_FAILED, 4),
    (STATE_CI_NOT_STARTED, 5),
    (STATE_CI_TIMEOUT, 6),
    (STATE_PR_MERGE_REQUIRED, 7),
    (STATE_LANDING_ERROR, 9),
  ];
  let mut codes = Vec::new();
  for (state, expected) in states {
    let code = LandState::try_from(state).expect("state parses").exit_code();
    assert_eq!(code, expected, "state {state}");
    codes.push(code);
  }
  let nonzero: HashSet<i32> = codes.into_iter().filter(|code| *code != 0).collect();
  assert_eq!(nonzero.len(), 7);
}

#[test]
fn the_landing_record_round_trips_through_landing_json() {
  let session = tempfile::tempdir().expect("temporary directory is available");
  let record = LandingRecord {
    approved_sha: None,
    state: STATE_LANDED.to_string(),
    repo: "owner/repo".to_string(),
    base: "main".to_string(),
    sha: "a".repeat(40),
    pr_url: Some("https://github.com/owner/repo/pull/7".to_string()),
    checks: vec![CheckRow {
      name: "rust-test".to_string(),
      conclusion: Some("success".to_string()),
      url: Some("https://runs/1".to_string()),
      completed_at: Some("2026-11-10T03:00:00Z".to_string()),
    }],
    head_pushed_at: Some("2026-11-10T02:00:00Z".to_string()),
    ci_passed_at: Some("2026-11-10T03:01:00Z".to_string()),
    pushed_at: Some("2026-11-10T03:02:00Z".to_string()),
    rebase_retries: 1,
    queue_ref: None,
    base_before: Some("b".repeat(40)),
    fix_rounds: 1,
    prior_write: None,
    new_failures: Some(vec![NewFailure {
      check: "rust-test".to_string(),
      test: Some("land::tests::breaks".to_string()),
      step: None,
      url: Some("https://runs/1".to_string()),
      cut_off: None,
    }]),
    screenshot_check: None,
    error: Some("GitHub refused the check-run read".to_string()),
  };
  write_landing_record(session.path(), &record).expect("the record is written");
  assert_eq!(read_landing_record(session.path()).expect("the record is read"), Some(record));
}

/// A record a release before this one wrote still reads: a field that release carried and this one dropped is
/// ignored.
#[test]
fn a_landing_record_with_a_field_this_release_dropped_still_reads() {
  let session = tempfile::tempdir().expect("temporary directory is available");
  let record = record(STATE_LANDED, &"a".repeat(40), "2026-11-10T02:00:00Z", 0);
  let mut text = serde_json::to_string_pretty(&record).expect("the record serializes");
  let dropped = concat!("final_", "step", "_taken");
  text = text.replacen('{', &format!("{{\"{dropped}\":true,"), 1);
  std::fs::write(session.path().join(LANDING_FILE_NAME), text).expect("the record is written");
  assert_eq!(read_landing_record(session.path()).expect("the record is read"), Some(record));
}

#[test]
fn a_malformed_landing_record_is_an_error_and_a_missing_one_is_none() {
  let session = tempfile::tempdir().expect("temporary directory is available");
  assert_eq!(read_landing_record(session.path()).expect("no record reads as none"), None);
  std::fs::write(session.path().join(LANDING_FILE_NAME), "{not json").expect("the malformed record is written");
  assert!(read_landing_record(session.path()).is_err());
}

#[test]
fn the_remote_url_names_the_owner_repo_path() {
  assert_eq!(git::repo_from_remote_url("https://github.com/owner/repo.git"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("git@github.com:owner/repo.git"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("ssh://git@github.com/owner/repo"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("ssh://git@github.com:22/owner/repo.git"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("https://github.com/owner/repo/"), Some("owner/repo".to_string()));
  assert_eq!(git::repo_from_remote_url("not-a-remote"), None);
}

/// The check reads each changed file that still exists, and a changed Rust file's whole crate, so a `cfg(test)`
/// module declared in an unchanged parent is test code. A file the diff removed is left out.
#[test]
fn the_literal_check_reads_the_changed_files_and_the_crates_of_changed_rust_files() {
  use std::fs;
  let root = tempfile::tempdir().unwrap();
  let worktree = root.path();
  let crate_dir = worktree.join("rust/crates/x/y");
  fs::create_dir_all(crate_dir.join("src")).unwrap();
  fs::write(crate_dir.join("Cargo.toml"), "[package]\n").unwrap();
  fs::write(crate_dir.join("src/lib.rs"), "").unwrap();
  fs::write(crate_dir.join("src/extra.rs"), "").unwrap();
  fs::create_dir_all(worktree.join("scripts")).unwrap();
  fs::write(worktree.join("scripts/run.sh"), "").unwrap();
  fs::write(worktree.join("scripts/notes.txt"), "").unwrap();
  let changed =
    ["rust/crates/x/y/src/extra.rs".to_string(), "scripts/run.sh".to_string(), "scripts/removed.sh".to_string()];
  assert_eq!(literal_check_paths(worktree, &changed).unwrap(), vec![crate_dir, worktree.join("scripts/run.sh")]);
  // A path under a regular file fails to stat with something other than "not found": that is an error, not a skip.
  assert!(literal_check_paths(worktree, &["scripts/notes.txt/run.sh".to_string()]).is_err());
}

/// A changed file that holds a backend literal refuses the landing and names its file and line; once the literal is
/// gone the same file passes.
#[test]
fn a_backend_literal_in_a_changed_file_refuses_the_landing_and_a_clean_file_passes() {
  use std::fs;
  let root = tempfile::tempdir().unwrap();
  let worktree = root.path();
  fs::create_dir_all(worktree.join("scripts")).unwrap();
  fs::write(worktree.join("scripts/run.sh"), "echo ok\nmodel=claude-opus-5-5\n").unwrap();
  let paths = [worktree.join("scripts/run.sh")];
  let added = AddedLines::from([(PathBuf::from("scripts/run.sh"), BTreeSet::from([2]))]);
  let text = format!(
    "{:#}",
    refuse_backend_literals(&RuntimeHooks::new(), &worktree.join("home"), worktree, &paths, &added).unwrap_err()
  );
  assert!(text.contains("scripts/run.sh:2") && text.contains("claude-opus-5-5"), "{text}");

  fs::write(worktree.join("scripts/run.sh"), "echo ok\n").unwrap();
  refuse_backend_literals(&RuntimeHooks::new(), &worktree.join("home"), worktree, &paths, &added)
    .expect("a clean file passes");
}

/// A `gh api` runner that answers each endpoint with the body whose needle the endpoint contains.
pub(super) fn scripted_gh(
  answers: Vec<(&'static str, Value)>,
) -> impl Fn(Vec<String>) -> std::future::Ready<anyhow::Result<GhOutput>> {
  move |args: Vec<String>| {
    let endpoint = args.iter().find(|arg| answers.iter().any(|(needle, _)| arg.contains(needle))).cloned();
    let endpoint = endpoint.expect("the script answers one of the arguments");
    let (_, body) = answers.iter().find(|(needle, _)| endpoint.contains(needle)).expect("the script has the endpoint");
    let stdout = format!("HTTP/2.0 200 OK\r\n\r\n{body}").into_bytes();
    std::future::ready(Ok(GhOutput { success: true, stdout, stderr: String::new() }))
  }
}

/// Each check run joins the workflow run of its check suite, which names the event the check ran on. A check whose suite
/// has no workflow run in the list keeps no event, run id or jobs URL.
#[tokio::test]
async fn a_check_run_joins_the_workflow_run_of_its_check_suite() {
  let checks = json!({ "check_runs": [
    { "id": 21, "name": "rust-test", "status": "completed", "conclusion": "success",
      "completed_at": "2026-11-10T03:00:00Z", "html_url": "https://runs/rust-test", "check_suite": { "id": 11 } },
    { "id": 22, "name": "rust-lint", "status": "in_progress", "conclusion": null, "html_url": "https://runs/rust-lint",
      "check_suite": { "id": 12 } },
    { "id": 23, "name": "orphan", "status": "queued", "conclusion": null, "check_suite": { "id": 13 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 100, "check_suite_id": 11, "event": "push", "conclusion": "success",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/100/jobs" },
    { "id": 101, "check_suite_id": 12, "event": "pull_request",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/101/jobs" },
  ] });
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "abc123", &[]).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let joined: Vec<(&str, Option<&str>, Option<i64>)> =
    observed.iter().map(|run| (run.name.as_str(), run.event.as_deref(), run.run_id)).collect();
  assert_eq!(
    joined,
    [("rust-test", Some("push"), Some(100)), ("rust-lint", Some("pull_request"), Some(101)), ("orphan", None, None)]
  );
  assert_eq!(observed[0].conclusion.as_deref(), Some("success"));
  assert_eq!(observed[1].conclusion, None, "a run still going has no conclusion");
  assert_eq!(
    observed[0].jobs_url.as_deref(),
    Some("https://api.github.com/repos/acme/widgets/actions/runs/100/jobs"),
    "the check run reads the jobs of the workflow run it joins"
  );
}

/// A pull_request check keeps its newest run by check run id: a rerun or a newer head leaves an older run of the check
/// beside the newer one, and only the newer holds a verdict. The push run of the same check is kept as it is.
#[tokio::test]
async fn a_pull_request_check_keeps_its_newest_run() {
  let checks = json!({ "check_runs": [
    { "id": 31, "name": "rust-test", "status": "completed", "conclusion": "cancelled", "check_suite": { "id": 11 } },
    { "id": 32, "name": "rust-test", "status": "completed", "conclusion": "success", "check_suite": { "id": 12 } },
    { "id": 33, "name": "rust-test", "status": "completed", "conclusion": "success", "check_suite": { "id": 13 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 100, "check_suite_id": 11, "event": "pull_request",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/100/jobs" },
    { "id": 101, "check_suite_id": 12, "event": "pull_request",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/101/jobs" },
    { "id": 102, "check_suite_id": 13, "event": "push", "conclusion": "success",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/102/jobs" },
  ] });
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "abc123", &[]).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let kept: Vec<(i64, Option<&str>, Option<&str>)> =
    observed.iter().map(|run| (run.id, run.event.as_deref(), run.conclusion.as_deref())).collect();
  assert_eq!(kept, [(32, Some("pull_request"), Some("success")), (33, Some("push"), Some("success"))]);
}

/// Two workflow runs of one check suite cannot name one event for its checks, so the read is an error.
#[tokio::test]
async fn two_workflow_runs_of_one_check_suite_are_an_error() {
  let checks = json!({ "check_runs": [{ "name": "rust-test", "check_suite": { "id": 11 } }] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 100, "check_suite_id": 11, "event": "push",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/100/jobs" },
    { "id": 101, "check_suite_id": 11, "event": "pull_request",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/101/jobs" },
  ] });
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  assert!(join_runs(&run, &EtagCache::default(), "acme/widgets", "abc123", &[]).await.is_err());
}

/// A failure of the test `name` in the binary `suite`, with its `detail`.
fn failure_of(name: &str, detail: &str) -> TestId {
  TestId { binary: "suite".to_string(), name: name.to_string(), detail: detail.to_string() }
}

/// The reds of one commit's runs: each check with the failing tests its red run names (`None` when it names none).
fn reds_of(entries: &[(&str, Option<Vec<TestId>>)]) -> Reds {
  let mut reds = Reds::default();
  for (check, tests) in entries {
    reds.add(check, tests.clone().unwrap_or_default().into_iter().map(Failed::Test).collect());
  }
  reds
}

/// A failure of the head's red run of `check`.
fn finding(check: &str, test: Option<TestId>) -> Finding {
  Finding {
    check: check.to_string(),
    failed: test.map(Failed::Test),
    url: Some(format!("https://runs.example.test/{check}")),
    pull_request_only: false,
    cut_off: None,
  }
}

/// A failed step of the red check `check`.
fn finding_step(check: &str, step: &str) -> Finding {
  Finding {
    check: check.to_string(),
    failed: Some(Failed::Step(step.to_string())),
    url: Some(format!("https://runs.example.test/{check}")),
    pull_request_only: false,
    cut_off: None,
  }
}

/// The failures that count, named as `(check, test)` pairs.
fn counted(verdict: &Verdict) -> Vec<(String, Option<String>)> {
  verdict.new.iter().map(|failure| (failure.check.clone(), failure.test.clone())).collect()
}

/// A cut-off step is a CI failure of its check, which names no test and carries the note that names the step and limit.
#[test]
fn a_cut_off_step_counts_as_a_failure_of_its_check_with_its_note() {
  let note = "step \"Run selected node integration tests\" hit its 780 s time limit; its JUnit report is cut off";
  let mut cut = finding("node-integration", None);
  cut.cut_off = Some(note.to_string());
  let verdict = classify(&[cut], &Reds::default(), false, None);
  assert_eq!(counted(&verdict), vec![("node-integration".to_string(), None)]);
  assert_eq!(verdict.new[0].cut_off.as_deref(), Some(note));
}

/// A cut-off red that the newest main does not hold is ignored, and the note that names it still names the step and its
/// limit rather than "no test named".
#[test]
fn an_ignored_cut_off_red_keeps_its_step_and_limit_in_the_note() {
  let note = "step \"Run selected node integration tests\" hit its 780 s time limit; its JUnit report is cut off";
  let mut cut = finding("node-integration", None);
  cut.cut_off = Some(note.to_string());
  let verdict = classify(&[cut], &Reds::default(), false, Some(("newer", &Reds::default())));
  assert!(verdict.new.is_empty());
  let text = ignored_note("abc", &verdict.ignored);
  assert!(text.contains(&format!("node-integration ({note}): ")), "{text}");
  assert!(!text.contains("no test named"), "{text}");
}

#[test]
fn a_failure_detail_is_its_first_message_line_without_the_process_or_locations() {
  let release = "thread 'trial' (215556) panicked at crates/app/script-tests/tests/release/main.rs:2746:3:\nassertion `left == right` failed: rc=0\nstdout:\nSERVE PASS Startup pid=220997 memory_max=17179869184";
  let rerun = "thread 'trial' (9001) panicked at crates/app/script-tests/tests/release/main.rs:2800:3:\nassertion `left == right` failed: rc=0\nstdout:\nSERVE PASS Startup pid=5 memory_max=1";
  assert_eq!(failure_details(release, ""), ["assertion `left == right` failed: rc=0"]);
  assert_eq!(failure_details(release, ""), failure_details(rerun, ""));
}

#[test]
fn a_module_cycle_is_one_failure_per_cycle_named_by_package_and_modules() {
  let text = "thread 'no_crate_has_a_module_cycle' (243189) panicked at crates/app/structure/tests/structure.rs:3112:3:\nmodule cycle in charliebot-usage-page among 2 modules: ledger, list_usd\n  crates/features/usage/src/ledger.rs:14 ledger -> list_usd\n  crates/features/usage/src/list_usd.rs:127 list_usd -> ledger\nMove the shared definitions to a leaf module that both use, or merge the modules.\nmodule cycle in charliebot-cli among 2 modules: artifact, kept_read\n  crates/app/cli/src/artifact.rs:9 artifact -> kept_read\n  crates/app/cli/src/kept_read.rs:4 kept_read -> artifact\nMove the shared definitions to a leaf module that both use, or merge the modules.";
  let moved = text.replace("ledger.rs:14", "ledger.rs:40").replace("structure.rs:3112:3", "structure.rs:3120:3");
  assert_eq!(
    failure_details(text, ""),
    [
      "module cycle in charliebot-usage-page among 2 modules: ledger, list_usd",
      "module cycle in charliebot-cli among 2 modules: artifact, kept_read",
    ]
  );
  assert_eq!(failure_details(text, ""), failure_details(&moved, ""));
}

#[test]
fn an_empty_body_takes_the_message_and_a_header_alone_has_no_detail() {
  assert_eq!(failure_details("", "panicked"), ["panicked"]);
  assert_eq!(failure_details("  \n", "thread 'x' (7) panicked at a/b.rs:1:2"), [""]);
  assert_eq!(failure_details("expected line 12 at x.rs:3:4", ""), ["expected line 12 at x.rs:3:4"]);
}

#[test]
fn a_testcase_that_names_several_cycles_is_one_failure_per_cycle() {
  let xml = r#"<testsuites><testsuite name="structure"><testcase name="no_crate_has_a_module_cycle" classname="charliebot-structure::structure"><failure message="thread &apos;x&apos; (7) panicked at s.rs:1:1">thread 'x' (7) panicked at s.rs:1:1:
module cycle in a among 2 modules: m, n
  s.rs:1 m -> n
module cycle in b among 2 modules: p, q
  s.rs:2 p -> q</failure></testcase></testsuite></testsuites>"#;
  let details: Vec<String> =
    failing_tests(xml).expect("the report parses").into_iter().map(|test| test.detail).collect();
  assert_eq!(details, ["module cycle in a among 2 modules: m, n", "module cycle in b among 2 modules: p, q"]);
}

#[test]
fn a_red_that_the_newest_main_does_not_hold_is_ignored() {
  // A flake of the head: red on its run, and the newest main commit has no red run of the check.
  let findings = [finding("rust-test", Some(failure_of("breaks", "boom")))];
  let verdict = classify(&findings, &Reds::default(), true, Some(("newer", &Reds::default())));
  assert!(verdict.new.is_empty());
  assert_eq!(verdict.ignored.len(), 1);
  assert_eq!(verdict.main.as_deref(), Some("newer"));
}

#[test]
fn a_red_that_the_newest_main_still_holds_under_the_same_detail_counts() {
  let test = failure_of("breaks", "boom");
  let findings = [finding("rust-test", Some(test.clone()))];
  let current = reds_of(&[("rust-test", Some(vec![test]))]);
  let verdict = classify(&findings, &Reds::default(), true, Some(("newer", &current)));
  assert_eq!(counted(&verdict), [("rust-test".to_string(), Some("breaks".to_string()))]);
  assert!(verdict.ignored.is_empty());
}

#[test]
fn a_failure_that_differs_from_the_inherited_one_only_in_its_numbers_is_inherited() {
  // The recorded pair: the head fails "served 10260", and the commit it replaces fails "served 10263" of the same test.
  // The pre-queue gate judges a head the same way, against the reds of main's newest concluded commit.
  let findings = [finding("session-api", Some(failure_of("first_screen_trim", "served 10260 over the budget")))];
  let parent = reds_of(&[("session-api", Some(vec![failure_of("first_screen_trim", "served 10263 over the budget")]))]);
  let verdict = classify(&findings, &parent, true, None);
  assert!(verdict.new.is_empty());
  assert_eq!(verdict.ignored.len(), 1);
}

#[test]
fn a_failure_of_another_test_or_with_other_words_or_that_the_parent_passes_stays_new() {
  let parent = reds_of(&[("session-api", Some(vec![failure_of("first_screen_trim", "served 10263 over the budget")]))]);
  let other_test = finding("session-api", Some(failure_of("other_test", "served 10260 over the budget")));
  let other_words = finding("session-api", Some(failure_of("first_screen_trim", "served 10260 under the budget")));
  assert_eq!(classify(&[other_test], &parent, true, None).new.len(), 1);
  assert_eq!(classify(&[other_words], &parent, true, None).new.len(), 1);
  let passed_by_parent = finding("session-api", Some(failure_of("first_screen_trim", "served 10260 over the budget")));
  assert_eq!(classify(&[passed_by_parent], &Reds::default(), true, None).new.len(), 1);
}

#[test]
fn a_module_cycle_that_main_fixed_is_ignored_even_when_main_has_another_cycle_of_the_test() {
  // The head's cycle is gone from main, which holds a different cycle of the same test.
  let head =
    failure_of("no_crate_has_a_module_cycle", "module cycle in charliebot-cli among 2 modules: artifact, kept_read");
  let main = failure_of(
    "no_crate_has_a_module_cycle",
    "module cycle in charliebot-usage-page among 2 modules: ledger, list_usd",
  );
  let findings = [finding("structure", Some(head))];
  let current = reds_of(&[("structure", Some(vec![main]))]);
  let verdict = classify(&findings, &Reds::default(), true, Some(("newer", &current)));
  assert!(verdict.new.is_empty());
  assert_eq!(verdict.ignored.len(), 1);
}

#[test]
fn a_failure_the_parent_had_under_the_same_test_and_detail_is_inherited() {
  let test = failure_of("breaks", "boom");
  let findings = [finding("rust-test", Some(test.clone()))];
  let parent = reds_of(&[("rust-test", Some(vec![test.clone()]))]);
  let current = reds_of(&[("rust-test", Some(vec![test]))]);
  assert!(classify(&findings, &parent, true, Some(("newer", &current))).new.is_empty());
  // A parent that is the chain's previous write inherits nothing, so the same failure is new.
  assert_eq!(
    counted(&classify(&findings, &parent, false, None)),
    [("rust-test".to_string(), Some("breaks".to_string()))]
  );
}

#[test]
fn a_red_check_without_test_names_counts_while_the_newest_main_has_a_red_run_of_it() {
  let findings = [finding("rust-test", None)];
  let parent = reds_of(&[("rust-test", None)]);
  assert_eq!(counted(&classify(&findings, &parent, true, None)), [("rust-test".to_string(), None)]);
  let red = reds_of(&[("rust-test", None)]);
  assert_eq!(counted(&classify(&findings, &Reds::default(), true, Some(("newer", &red)))).len(), 1);
  assert!(classify(&findings, &Reds::default(), true, Some(("newer", &Reds::default()))).new.is_empty());
}

#[test]
fn a_failed_job_without_named_tests_is_compared_and_reported_by_step() {
  let mut main = Reds::default();
  main.add("lint", vec![Failed::Step("format".to_string())]);
  let same_step = [finding_step("lint", "format")];
  assert!(classify(&same_step, &main, true, None).new.is_empty());

  let different_steps = [finding_step("lint", "format"), finding_step("lint", "clippy")];
  let verdict = classify(&different_steps, &main, true, None);
  assert_eq!(verdict.new.len(), 1);
  assert_eq!(verdict.new[0].step.as_deref(), Some("clippy"));
  assert_eq!(verdict.new[0].url.as_deref(), Some("https://runs.example.test/lint"));
}

#[test]
fn a_newest_main_red_run_that_names_no_test_holds_every_failure_of_its_check() {
  let findings = [finding("rust-test", Some(failure_of("breaks", "boom")))];
  let current = reds_of(&[("rust-test", None)]);
  assert_eq!(counted(&classify(&findings, &Reds::default(), true, Some(("newer", &current)))).len(), 1);
}

#[test]
fn the_head_judged_as_the_newest_main_keeps_every_failure_the_parent_lacks() {
  let findings = [finding("rust-test", Some(failure_of("breaks", "boom")))];
  let verdict = classify(&findings, &Reds::default(), true, None);
  assert_eq!(counted(&verdict).len(), 1);
  assert_eq!(verdict.main, None);
}

/// The two `rust-integration` failures that PR #7068's parent a10a49a88f already had.
pub(super) const PARENT_INTEGRATION: [&str; 2] = [
  "delegate::repo_less_request_passes_the_schema_gate",
  "worker_run::a_router_failure_takes_the_pool_and_records_the_failure",
];

/// The eleven `rust-integration` failures that PR #7068's commit eef9b1c531 adds over its parent, and that ca72de309c
/// repaired.
pub(super) const ADDED_INTEGRATION: [&str; 11] = [
  "charliebot-script-tests::release test_trial_serve_disables_every_cron_task_of_its_home_before_its_server_starts",
  "charliebot-script-tests::release test_trial_serve_view_seed_binds_the_seeded_defaults_to_its_first_session",
  "charliebot-server::startup_signal a_default_cron_entry_naming_a_missing_backend_does_not_stop_the_start",
  "charliebot-server::startup_signal startup_seeds_the_missing_default_cron_files",
  "charliebot-usage-page page::tests::last_week_reads_the_same_rows_on_the_table_and_the_aggregate",
  "charliebot-usage-page page::tests::ledger_stamps_name_their_zone_day_and_the_week_holds_them",
  "charliebot-usage-page page::tests::the_to_date_window_names_no_end_before_its_start",
  "charliebot-usage-page page::tests::this_week_to_date_runs_from_monday_midnight_to_the_capture",
  "charliebot-cli::setup the_runner_calls_each_step_in_registration_order_with_the_dry_run_flag",
  "charliebot-cli::setup the_runner_calls_each_step_in_registration_order_and_writes_the_scratch_home_in_a_real_run",
  "charliebot-cli::setup the_seeded_host_files_match_the_recorded_bytes",
];

/// The `rust-integration` findings of a head that names `names` as its failing tests.
fn integration_findings(names: &[&str]) -> Vec<Finding> {
  names.iter().map(|name| finding("rust-integration", Some(failure_of(name, "boom")))).collect()
}

/// A failure the head adds that the newest main commit no longer fails is repaired: it does not count, and the verdict
/// lists it, so a landed record can still name it. The failures the parent has are neither counted nor listed.
#[test]
fn a_failure_the_head_adds_that_the_newest_main_repaired_is_listed_as_repaired() {
  let parent = reds_of(&[("rust-integration", Some(test_ids_of(&PARENT_INTEGRATION)))]);
  let head: Vec<&str> = PARENT_INTEGRATION.iter().chain(&ADDED_INTEGRATION).copied().collect();
  let verdict = classify(&integration_findings(&head), &parent, true, Some(("newer", &Reds::default())));
  assert!(verdict.new.is_empty(), "{:?}", counted(&verdict));
  let repaired: Vec<String> = verdict.repaired.iter().filter_map(|failure| failure.test.clone()).collect();
  assert_eq!(repaired, ADDED_INTEGRATION.map(str::to_string));
  assert_eq!(verdict.ignored.len(), 13, "the two inherited failures and the eleven repaired ones are ignored");
  assert_eq!(verdict.main.as_deref(), Some("newer"));
}

/// A failure that the parent also has is inherited: it is ignored, and it is not listed as repaired even when the newest
/// main commit no longer fails it.
#[test]
fn a_failure_the_parent_also_has_is_neither_counted_nor_listed_as_repaired() {
  let parent = reds_of(&[("rust-integration", Some(test_ids_of(&PARENT_INTEGRATION[..1])))]);
  let verdict =
    classify(&integration_findings(&PARENT_INTEGRATION[..1]), &parent, true, Some(("newer", &Reds::default())));
  assert!(verdict.new.is_empty());
  assert!(verdict.repaired.is_empty());
  assert_eq!(verdict.ignored.len(), 1);
}

/// A red job whose report names no failing test has no test to match against the parent or the newest main. Its job is
/// repaired by the newest main commit, and the report names it as unreadable by test rather than as a silent pass.
#[test]
fn a_red_job_whose_report_names_no_test_is_repaired_and_named_as_unreadable_by_test() {
  let verdict =
    classify(&[finding("rust-integration", None)], &Reds::default(), true, Some(("newer", &Reds::default())));
  assert!(verdict.new.is_empty());
  assert_eq!(counted_repaired(&verdict), [("rust-integration".to_string(), None)]);
  assert_eq!(failure_names(&verdict.repaired), "rust-integration (cannot be read by test: no failing test named)");
  let note = ignored_note("abc", &verdict.ignored);
  assert!(note.contains("rust-integration (cannot be read by test: no failing test named): "), "{note}");
}

/// The test names of the failures `names` name, under one detail.
fn test_ids_of(names: &[&str]) -> Vec<TestId> {
  names.iter().map(|name| failure_of(name, "boom")).collect()
}

/// The repaired failures, named as `(check, test)` pairs.
fn counted_repaired(verdict: &Verdict) -> Vec<(String, Option<String>)> {
  verdict.repaired.iter().map(|failure| (failure.check.clone(), failure.test.clone())).collect()
}

/// Each watch of a commit polls the commit's check list, and the list does not change between the polls. A poller that
/// keeps the ETags of its reads sends them on each poll, so GitHub answers 304; GitHub does not count that answer against
/// the primary limit. The counted reads of a poll therefore stay at the first poll's, whatever the number of watches.
#[tokio::test]
async fn repeat_polls_of_an_unchanged_check_list_are_not_counted_reads() {
  const WATCHES: usize = 40;
  const POLLS: usize = 3;
  let checks = json!({ "check_runs": [
    { "id": 21, "name": "rust-test", "conclusion": "success", "completed_at": "2026-11-10T03:00:00Z",
      "html_url": "https://runs/rust-test", "check_suite": { "id": 11 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [ { "id": 100, "check_suite_id": 11, "event": "push",
    "conclusion": "success", "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/100/jobs" } ] });
  let answers = [("check-runs", checks.to_string()), ("actions/runs", workflow_runs.to_string())];
  let counted = std::cell::Cell::new(0);
  let conditional = std::cell::Cell::new(0);
  let run = |args: Vec<String>| {
    let (needle, body) = answers
      .iter()
      .find(|(needle, _)| args.iter().any(|arg| arg.contains(needle)))
      .expect("the script answers one of the arguments");
    let etag = format!("\"{needle}\"");
    let sent = args.windows(2).find(|pair| pair[0] == "-H").map(|pair| pair[1].clone());
    let expected = format!("If-None-Match: {etag}");
    let answer = if sent.as_deref() == Some(expected.as_str()) {
      conditional.set(conditional.get() + 1);
      GhOutput {
        success: false,
        stdout: format!("HTTP/2.0 304 Not Modified\r\netag: {etag}\r\n\r\n").into_bytes(),
        stderr: String::new(),
      }
    } else {
      counted.set(counted.get() + 1);
      let stdout = format!("HTTP/2.0 200 OK\r\netag: {etag}\r\n\r\n{body}").into_bytes();
      GhOutput { success: true, stdout, stderr: String::new() }
    };
    std::future::ready(Ok(answer))
  };
  let caches: Vec<EtagCache> = (0..WATCHES).map(|_| EtagCache::default()).collect();
  for poll in 0..POLLS {
    let before = counted.get();
    for (watch, cache) in caches.iter().enumerate() {
      let sha = format!("commit-{watch}");
      join_runs(&run, cache, "acme/widgets", &sha, &[]).await.expect("the runs read");
    }
    // The first poll reads the check list and the workflow runs once per watch; later polls read them conditionally.
    let expected = if poll == 0 { 2 * WATCHES } else { 0 };
    assert_eq!(counted.get() - before, expected, "the counted reads of poll {poll}");
  }
  assert_eq!(conditional.get(), 2 * WATCHES * (POLLS - 1), "the later polls are conditional reads");
}

/// The pull_request check of one head commit as its wait reads it: queued until `done_at` on the tokio clock, then
/// concluded. Each read goes through `join_runs` with the fake's own ETag cache, and each `gh` call is counted by whether
/// GitHub answered it in full (`answered`) or with a 304 (`conditional`).
struct OneHeadCheck {
  done_at: tokio::time::Instant,
  cache: EtagCache,
  reads: std::cell::RefCell<Vec<tokio::time::Instant>>,
  answered: std::cell::Cell<usize>,
  conditional: std::cell::Cell<usize>,
}

impl LandRemote for OneHeadCheck {
  async fn observed_runs(&self, _ctx: &TaskLanding, sha: &str) -> anyhow::Result<RunsRead> {
    self.reads.borrow_mut().push(tokio::time::Instant::now());
    let done = tokio::time::Instant::now() >= self.done_at;
    let run = |args: Vec<String>| {
      let (output, conditional) = head_check_answer(&args, done);
      let counter = if conditional { &self.conditional } else { &self.answered };
      counter.set(counter.get() + 1);
      std::future::ready(Ok(output))
    };
    join_runs(&run, &self.cache, "acme/widgets", sha, &[]).await
  }

  async fn run_jobs(&self, _ctx: &TaskLanding, _jobs_url: &str) -> anyhow::Result<PagedRead> {
    unreachable!("the wait reads only the check runs")
  }

  async fn failing_tests(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<Option<JobFailures>> {
    unreachable!("the wait reads only the check runs")
  }

  async fn failed_steps(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<Vec<String>> {
    unreachable!("the wait reads only the check runs")
  }

  async fn close_task_prs(&self, _ctx: &TaskLanding, _published: &str, _sha: &str) -> anyhow::Result<()> {
    unreachable!("the wait reads only the check runs")
  }

  async fn ready_pr(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<()> {
    unreachable!("the wait reads only the check runs")
  }

  async fn rerun_job(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<()> {
    unreachable!("the wait reads only the check runs")
  }

  async fn pr_text(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<super::shared::ResolvedPrText> {
    unreachable!("the wait reads only the check runs")
  }
}

/// GitHub's answer to a read of a head's check list or workflow runs, in the state the check is in. A read that sends the
/// ETag of that state gets a 304; the flag says which answer this is.
fn head_check_answer(args: &[String], done: bool) -> (GhOutput, bool) {
  let (name, body) = if args.iter().any(|arg| arg.contains("check-runs")) {
    ("check-runs", head_check_list(done))
  } else {
    ("actions/runs", head_workflow_list(done))
  };
  let etag = format!("\"{name}-{done}\"");
  let sent = args.windows(2).find(|pair| pair[0] == "-H").map(|pair| pair[1].as_str());
  if sent == Some(format!("If-None-Match: {etag}").as_str()) {
    let stdout = format!("HTTP/2.0 304 Not Modified\r\netag: {etag}\r\n\r\n").into_bytes();
    return (GhOutput { success: false, stdout, stderr: String::new() }, true);
  }
  let stdout = format!("HTTP/2.0 200 OK\r\netag: {etag}\r\n\r\n{body}").into_bytes();
  (GhOutput { success: true, stdout, stderr: String::new() }, false)
}

/// The check list of a head with one `rust-test` check, which concludes once `done`.
fn head_check_list(done: bool) -> String {
  let (status, conclusion, completed_at) = if done {
    ("completed", json!("success"), json!("2026-12-16T00:30:00Z"))
  } else {
    ("in_progress", Value::Null, Value::Null)
  };
  json!({ "check_runs": [{
    "id": 21, "name": "rust-test", "status": status, "conclusion": conclusion, "completed_at": completed_at,
    "html_url": "https://runs/rust-test", "started_at": "2026-12-16T00:00:00Z", "check_suite": { "id": 11 }
  }] })
  .to_string()
}

/// The workflow run of that check, which concludes with it.
fn head_workflow_list(done: bool) -> String {
  let conclusion = if done { json!("success") } else { Value::Null };
  json!({ "workflow_runs": [{
    "id": 100, "check_suite_id": 11, "event": "pull_request", "conclusion": conclusion,
    "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/100/jobs"
  }] })
  .to_string()
}

/// A head's wait for its checks reads them every `check_poll`, which is 30 s in production. Each read after the first
/// sends the ETag of the state it saw, so GitHub answers 304 while the checks do not change, and that answer costs no
/// rate limit. The wait ends on the read that sees the check concluded.
#[tokio::test(start_paused = true)]
async fn a_head_wait_reads_its_checks_every_30_seconds_through_its_etag_cache() {
  let sha = "0123456789abcdef0123456789abcdef01234567";
  let remote = OneHeadCheck {
    done_at: tokio::time::Instant::now() + Duration::from_secs(5 * 60),
    cache: EtagCache::default(),
    reads: std::cell::RefCell::new(Vec::new()),
    answered: std::cell::Cell::new(0),
    conditional: std::cell::Cell::new(0),
  };
  let ctx = TaskLanding::for_pull_request(Path::new("."), "acme/widgets", "main");
  let expectation = Expectation::of(
    &["rust-test".to_string()],
    &[WorkflowJobs {
      path: ".github/workflows/ci.yml".to_string(),
      events: vec!["pull_request".to_string()],
      jobs: vec!["rust-test".to_string()],
      needs: BTreeMap::new(),
    }],
  )
  .expect("the expectation");
  let since = super::shared::now_rfc3339();
  let watch = super::main_verdict::Watch {
    since: &since,
    cadence: crate::land_queue::Cadence::PRODUCTION,
    limit_secs: super::ci_gate::TIMEOUT_SECS,
  };
  let mut clock = WatchClock::start(watch.since, watch.cadence.poll).expect("the clock");
  let outcome = super::head_gate::await_head_runs(&remote, &ctx, sha, &expectation, &Reruns::new(), &mut clock, watch)
    .await
    .expect("the head's checks read");
  assert!(outcome.is_ok(), "the check concluded, so the head's wait returns its runs");
  let reads = remote.reads.into_inner();
  let gaps: Vec<Duration> = reads.windows(2).map(|pair| pair[1] - pair[0]).collect();
  assert_eq!(gaps, vec![Duration::from_secs(30); 10], "the wait reads every 30 s");
  // The two lists are read on each poll. Both are answered in full at the first poll and at the poll that sees the
  // check concluded, and both are answered with a 304 at each of the polls between them.
  assert_eq!((remote.answered.get(), remote.conditional.get()), (4, 18), "answered and conditional reads");
}

/// A commit with no check run still reads its workflow runs: a push run that GitHub replaced before
/// any job started holds no check run, and only its workflow run shows it. With neither kind of
/// run, each read is one `gh` process.
#[tokio::test]
async fn a_commit_without_check_runs_reads_its_workflow_runs_too() {
  let starts = std::cell::Cell::new(0);
  let run = |args: Vec<String>| {
    starts.set(starts.get() + 1);
    let check_runs = args.iter().any(|arg| arg.contains("check-runs"));
    let body = if check_runs { "{\"check_runs\":[]}" } else { "{\"workflow_runs\":[]}" };
    let stdout = format!("HTTP/2.0 200 OK\r\netag: \"runs\"\r\n\r\n{body}").into_bytes();
    std::future::ready(Ok(GhOutput { success: true, stdout, stderr: String::new() }))
  };
  let observed = join_runs(&run, &EtagCache::default(), "acme/widgets", "commit", &[]).await.expect("the runs read");
  assert!(matches!(observed, RunsRead::Runs(ref runs) if runs.is_empty()), "no run is observed");
  assert_eq!(starts.get(), 2, "the check runs and the workflow runs are each read once");
}

/// The workflow files of the replay: the CI workflow of `CI_WORKFLOW`, the contract check and the
/// integration jobs.
fn replay_workflows() -> [(String, String); 3] {
  [
    workflow(".github/workflows/ci.yml", CI_WORKFLOW),
    workflow(
      ".github/workflows/pr-body.yml",
      "on:\n  pull_request:\n  push:\n    branches:\n      - main\njobs:\n  contract-check: {}\n",
    ),
    workflow(
      ".github/workflows/integration.yml",
      "on:\n  pull_request:\n  push:\n    branches:\n      - main\njobs:\n  node-integration: {}\n",
    ),
  ]
}

/// The answers GitHub gave for commit 79ac7d538b, which PR #7290 landed. Its CI and Integration
/// push runs were cancelled before any job started, so no check run of their suites exists; its
/// pull_request runs of the same commit were skipped; its contract-check push run succeeded. The
/// cancelled jobs join as replaced push rows, so no required check is missing.
#[tokio::test]
async fn a_push_run_cancelled_before_any_job_joins_as_replaced_rows_of_its_jobs() {
  let checks = json!({ "check_runs": [
    { "id": 31, "name": "contract-check", "status": "completed", "conclusion": "success",
      "completed_at": "2026-12-17T17:16:05Z", "html_url": "https://runs/contract-check",
      "check_suite": { "id": 22 } },
    { "id": 32, "name": "rust-test", "status": "completed", "conclusion": "skipped",
      "started_at": "2026-12-17T17:15:47Z", "check_suite": { "id": 23 } },
    { "id": 33, "name": "Lint", "status": "completed", "conclusion": "skipped",
      "started_at": "2026-12-17T17:15:47Z", "check_suite": { "id": 23 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 50, "check_suite_id": 21, "event": "push", "conclusion": "cancelled",
      "path": ".github/workflows/ci.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/50/jobs" },
    { "id": 51, "check_suite_id": 23, "event": "pull_request", "conclusion": "skipped",
      "path": ".github/workflows/ci.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/51/jobs" },
    { "id": 52, "check_suite_id": 22, "event": "push", "conclusion": "success",
      "path": ".github/workflows/pr-body.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/52/jobs" },
    { "id": 53, "check_suite_id": 24, "event": "push", "conclusion": "cancelled",
      "path": ".github/workflows/integration.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/53/jobs" },
  ] });
  let workflows = replay_workflows();
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "79ac", &workflows).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let required: Vec<String> = ["rust-test", "Lint", "contract-check", "node-integration"].map(str::to_string).into();
  let expectation = Expectation::of(&required, &workflow_jobs(&workflows).expect("the workflows parse"))
    .expect("the required checks have push workflows");
  assert_eq!(expectation.missing(&observed), Vec::<String>::new(), "no required push check lacks a run");
  assert_eq!(expectation.replaced_on_main(&observed), ["Lint", "node-integration", "rust-test"]);
  let replaced: Vec<(&str, Option<i64>)> =
    observed.iter().filter(|run| ci_gate::replaced(run)).map(|run| (run.name.as_str(), run.run_id)).collect();
  assert_eq!(replaced, [("rust-test", Some(50)), ("Lint", Some(50)), ("node-integration", Some(53))]);
}

/// A push run still waiting for its turn has no job yet, so no check run of it exists. Each job it
/// declares joins as a row with no conclusion: the watch counts it as running, not as missing, and
/// the row is not replaced.
#[tokio::test]
async fn a_queued_push_run_stands_for_each_job_it_has_not_started() {
  let checks = json!({ "check_runs": [] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 50, "check_suite_id": 21, "event": "push", "conclusion": null,
      "path": ".github/workflows/ci.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/50/jobs" },
  ] });
  let workflows = replay_workflows();
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "79ac", &workflows).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let names: Vec<&str> = observed.iter().map(|run| run.name.as_str()).collect();
  assert_eq!(names, ["rust-test", "Lint"], "each job of the waiting run joins: {observed:?}");
  assert!(observed.iter().all(|run| run.conclusion.is_none() && !ci_gate::replaced(run)), "{observed:?}");
  let required: Vec<String> = ["rust-test", "Lint"].map(str::to_string).into();
  let expectation = Expectation::of(&required, &workflow_jobs(&workflows).expect("the workflows parse"))
    .expect("the required checks have push workflows");
  assert!(expectation.missing(&observed).is_empty(), "a waiting job is not missing: {observed:?}");
  assert!(expectation.running(&observed), "a waiting job is running: {observed:?}");
}

/// A cancelled push run names the workflow file it ran; a commit that does not hold that file has
/// no jobs to read for it, so the read is an error rather than a run with no jobs.
#[tokio::test]
async fn a_cancelled_push_run_of_a_workflow_the_commit_lacks_is_an_error() {
  let checks = json!({ "check_runs": [] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 50, "check_suite_id": 21, "event": "push", "conclusion": "cancelled",
      "path": ".github/workflows/ci.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/50/jobs" },
  ] });
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  assert!(join_runs(&run, &EtagCache::default(), "acme/widgets", "79ac", &[]).await.is_err());
}

/// A pull_request run in progress whose `rust-test` job has registered, while its `Lint` job waits for an upstream job and
/// has no check run yet. `Lint` joins as a row of that run with no conclusion, so the head counts it as running, not as
/// missing.
#[tokio::test]
async fn an_in_progress_pull_request_run_stands_for_each_job_it_has_not_started() {
  let checks = json!({ "check_runs": [
    { "id": 32, "name": "rust-test", "status": "in_progress", "started_at": "2026-12-17T17:15:47Z",
      "check_suite": { "id": 23 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 51, "check_suite_id": 23, "event": "pull_request", "conclusion": null,
      "path": ".github/workflows/ci.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/51/jobs" },
  ] });
  let workflows = replay_workflows();
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "79ac", &workflows).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let waiting = observed.iter().find(|run| run.name == "Lint").expect("the waiting job joins");
  assert_eq!((waiting.id, waiting.event.as_deref(), waiting.run_id), (NO_CHECK_RUN, Some("pull_request"), Some(51)));
  assert!(waiting.conclusion.is_none(), "{waiting:?}");
  let required: Vec<String> = ["rust-test", "Lint"].map(str::to_string).into();
  let expectation = Expectation::of(&required, &workflow_jobs(&workflows).expect("the workflows parse"))
    .expect("the required checks have pull_request workflows");
  assert!(expectation.head_missing(&observed).is_empty(), "a waiting job is not missing: {observed:?}");
  assert_eq!(expectation.head_running(&observed), ["rust-test (pull_request)", "Lint (pull_request)"]);
}

/// A pull_request run that has registered no job gives no row: its required checks stay missing, so the head's
/// `NOT_STARTED_SECS` bound ends them as not started.
#[tokio::test]
async fn a_pull_request_run_with_no_registered_job_gives_no_row() {
  let checks = json!({ "check_runs": [] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 51, "check_suite_id": 23, "event": "pull_request", "conclusion": null,
      "path": ".github/workflows/ci.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/51/jobs" },
  ] });
  let workflows = replay_workflows();
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "79ac", &workflows).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  assert!(observed.is_empty(), "{observed:?}");
  let required: Vec<String> = ["rust-test", "Lint"].map(str::to_string).into();
  let expectation = Expectation::of(&required, &workflow_jobs(&workflows).expect("the workflows parse"))
    .expect("the required checks have pull_request workflows");
  assert_eq!(expectation.head_missing(&observed), ["Lint (pull_request)", "rust-test (pull_request)"]);
}

/// A pull_request run that concluded without registering `Lint` gives no row for it: the job will not register, so the
/// missing check ends at `NOT_STARTED_SECS`, not at `TIMEOUT_SECS`.
#[tokio::test]
async fn a_concluded_pull_request_run_gives_no_row_for_a_job_it_never_registered() {
  let checks = json!({ "check_runs": [
    { "id": 32, "name": "rust-test", "status": "completed", "conclusion": "success",
      "completed_at": "2026-12-17T17:20:00Z", "check_suite": { "id": 23 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 51, "check_suite_id": 23, "event": "pull_request", "conclusion": "failure",
      "path": ".github/workflows/ci.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/51/jobs" },
  ] });
  let workflows = replay_workflows();
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "79ac", &workflows).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let names: Vec<&str> = observed.iter().map(|run| run.name.as_str()).collect();
  assert_eq!(names, ["rust-test"], "{observed:?}");
  let required: Vec<String> = ["rust-test", "Lint"].map(str::to_string).into();
  let expectation = Expectation::of(&required, &workflow_jobs(&workflows).expect("the workflows parse"))
    .expect("the required checks have pull_request workflows");
  assert_eq!(expectation.head_missing(&observed), ["Lint (pull_request)"]);
  assert!(expectation.head_running(&observed).is_empty(), "{observed:?}");
}

/// A run of a workflow file that the commit does not hold, such as a dynamic workflow, declares no job, so it gives no row
/// and no error: the commit's other runs still join.
#[tokio::test]
async fn an_in_progress_run_of_a_workflow_the_commit_lacks_gives_no_row() {
  let checks = json!({ "check_runs": [
    { "id": 32, "name": "rust-test", "status": "in_progress", "started_at": "2026-12-17T17:15:47Z",
      "check_suite": { "id": 23 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 51, "check_suite_id": 23, "event": "pull_request", "conclusion": null,
      "path": ".github/workflows/codeql.yml",
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/51/jobs" },
  ] });
  let workflows = replay_workflows();
  let run = scripted_gh(vec![("check-runs", checks), ("actions/runs", workflow_runs)]);
  let RunsRead::Runs(observed) =
    join_runs(&run, &EtagCache::default(), "acme/widgets", "79ac", &workflows).await.expect("the runs read")
  else {
    panic!("the limit is not spent");
  };
  let names: Vec<&str> = observed.iter().map(|run| run.name.as_str()).collect();
  assert_eq!(names, ["rust-test"], "{observed:?}");
}

/// A git that cannot read the revision is an error that names it, so no caller reads it as a repository without
/// workflow files. A repository whose revision has no workflow directory has none, and that is not an error.
#[tokio::test]
#[ignore = "integration"]
async fn a_workflow_read_that_git_cannot_answer_is_an_error_and_a_repository_without_workflows_is_not() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let repo = root.path();
  let git = |args: &[&str]| {
    let status = std::process::Command::new("git")
      .args(["-c", "user.name=test", "-c", "user.email=test@example.test"])
      .args(args)
      .current_dir(repo)
      .status()
      .expect("git runs");
    assert!(status.success(), "git {args:?} failed");
  };
  git(&["init", "-q"]);
  git(&["commit", "-q", "--allow-empty", "-m", "init"]);
  let none = super::shared::workflow_files_at(repo, "HEAD").await.expect("a repository without workflows reads");
  assert!(none.is_empty(), "{none:?}");
  let err = super::shared::workflow_files_at(repo, "no-such-rev").await.expect_err("an unknown revision is an error");
  assert!(format!("{err:#}").contains("no-such-rev"), "{err:#}");
}
