use std::collections::BTreeSet;
use std::path::Path;

use super::ci_gate::{self, Expectation, ObservedRun, WorkflowJobs};
use super::failure_key::JobFailures;
use super::junit::failing_tests;
use super::main_verdict::{self, Failed, Finding, Reds, Verdict, classify};
use super::shared::{LandRemote, ResolvedPrText, TaskLanding};

const CHECK: &str = "rust-test";
const HEAD_URL: &str = "https://runs.example.test/head";
const MAIN_URL: &str = "https://runs.example.test/main";
const SLOW_STEP: &str = "Unit tests over 0.15 s alone";

/// The red job of the head and of main, each with the report its artifact holds and its failed steps.
struct Jobs {
  head: (String, Vec<&'static str>),
  main: (String, Vec<&'static str>),
}

impl Jobs {
  fn of(&self, run: &ObservedRun) -> &(String, Vec<&'static str>) {
    if run.url.as_deref() == Some(HEAD_URL) { &self.head } else { &self.main }
  }

  /// The verdict of the head's findings against main's reds, and whether the head repairs one of main's failures.
  async fn judge(&self) -> (Verdict, bool) {
    let workflow = WorkflowJobs {
      path: ".github/workflows/ci.yml".to_string(),
      events: vec!["push".to_string(), "pull_request".to_string()],
      jobs: vec![CHECK.to_string()],
      needs: std::collections::BTreeMap::new(),
    };
    let expectation = Expectation::of(&[CHECK.to_string()], &[workflow]).expect("the expectation");
    let ctx = TaskLanding::for_pull_request(Path::new("."), "acme/widgets", "main");
    let head = [red_run("pull_request", HEAD_URL)];
    let findings =
      main_verdict::findings(self, &ctx, &expectation, &head).await.expect("the head's findings");
    let reds = main_verdict::reds(self, &ctx, &expectation, &[red_run("push", MAIN_URL)])
      .await
      .expect("main's reds");
    (classify(&findings, &reds), main_verdict::repairs(&reds, &head, &findings))
  }
}

impl LandRemote for Jobs {
  async fn observed_runs(
    &self,
    _ctx: &TaskLanding,
    _sha: &str,
  ) -> anyhow::Result<ci_gate::RunsRead> {
    unreachable!("the verdict is given its runs")
  }

  async fn run_jobs(
    &self,
    _ctx: &TaskLanding,
    _jobs_url: &str,
  ) -> anyhow::Result<ci_gate::PagedRead> {
    unreachable!("the verdict reads no jobs")
  }

  async fn job_annotations(
    &self,
    _ctx: &TaskLanding,
    _run: &ObservedRun,
  ) -> anyhow::Result<ci_gate::PagedRead> {
    unreachable!("the verdict reads no annotation")
  }

  async fn rerun_job(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<()> {
    unreachable!("the verdict reruns no job")
  }

  async fn failing_tests(
    &self,
    _ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> anyhow::Result<Option<JobFailures>> {
    Ok(Some(JobFailures::Tests(failing_tests(&self.of(run).0)?)))
  }

  async fn job_log(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<String> {
    Ok(String::new())
  }

  async fn failed_steps(
    &self,
    _ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> anyhow::Result<Vec<String>> {
    Ok(self.of(run).1.iter().map(|step| step.to_string()).collect())
  }

  async fn close_task_prs(
    &self,
    _ctx: &TaskLanding,
    _published: &str,
    _sha: &str,
  ) -> anyhow::Result<()> {
    unreachable!("the verdict closes no PR")
  }

  async fn ready_pr(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<()> {
    unreachable!("the verdict marks no PR ready")
  }

  async fn pr_text(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<ResolvedPrText> {
    unreachable!("the verdict reads no PR text")
  }
}

fn red_run(event: &str, url: &str) -> ObservedRun {
  ObservedRun {
    name: CHECK.to_string(),
    conclusion: Some("failure".to_string()),
    url: Some(url.to_string()),
    completed_at: None,
    event: Some(event.to_string()),
    run_conclusion: None,
    run_id: Some(1),
    jobs_url: None,
    queued: false,
    started_at: None,
    rerun: false,
    id: 1,
  }
}

/// A report that names each of `names` as a slow test, as `dev/check-unit-test-time.mjs` writes it.
fn slow_report(names: &[&str]) -> String {
  let slow = include_str!("../../tests/fixtures/unit-test-time.xml");
  let testcases: String = names
    .iter()
    .map(|name| {
      format!(
        r#"<testcase name="{name}" classname="suite"><failure message="{}"/></testcase>"#,
        slow_message(slow)
      )
    })
    .collect();
  format!("<testsuites>{testcases}</testsuites>")
}

/// The failure message of the first testcase of the check's report.
fn slow_message(report: &str) -> String {
  failing_tests(report).expect("the fixture parses").remove(0).detail
}

fn new_names(verdict: &Verdict) -> Vec<(Option<&str>, Option<&str>)> {
  verdict.new.iter().map(|failure| (failure.test.as_deref(), failure.step.as_deref())).collect()
}

/// The report that `dev/check-unit-test-time.mjs` writes; its script test holds the check to these files.
#[test]
fn the_report_of_the_time_check_names_each_test_it_fails() {
  let found = failing_tests(include_str!("../../tests/fixtures/unit-test-time.xml"))
    .expect("the report parses");
  let named: Vec<(&str, &str)> =
    found.iter().map(|test| (test.name.as_str(), test.detail.as_str())).collect();
  assert_eq!(
    named,
    [
      ("slow_case", "unit test over its time limit alone"),
      ("broken <&> case", "unit test failed alone")
    ]
  );
  let none = include_str!("../../tests/fixtures/unit-test-time-none.xml");
  assert!(failing_tests(none).expect("the report parses").is_empty());
}

#[tokio::test]
async fn a_new_slow_test_counts_while_main_is_red_in_the_slow_test_step() {
  let jobs = Jobs {
    head: (slow_report(&["held", "first_new", "second_new"]), vec![SLOW_STEP]),
    main: (slow_report(&["held"]), vec![SLOW_STEP]),
  };
  let (verdict, _) = jobs.judge().await;
  assert_eq!(new_names(&verdict), [(Some("first_new"), None), (Some("second_new"), None)]);
  let ignored: Vec<Option<&str>> =
    verdict.ignored.iter().map(|ignored| ignored.test.as_deref()).collect();
  // The held test, and the failed step, which main has too.
  assert_eq!(ignored, [Some("held"), None]);
}

#[tokio::test]
async fn a_step_that_fails_only_on_the_head_counts_beside_an_inherited_test() {
  let main = (slow_report(&["held"]), vec![SLOW_STEP]);
  let jobs = Jobs {
    head: (slow_report(&["held"]), vec![SLOW_STEP, "No doc-tests run"]),
    main: main.clone(),
  };
  let (verdict, repairs) = jobs.judge().await;
  assert_eq!(new_names(&verdict), [(None, Some("No doc-tests run"))]);
  assert!(!repairs);

  let same = Jobs { head: main.clone(), main };
  let (verdict, repairs) = same.judge().await;
  assert!(verdict.new.is_empty());
  assert!(!repairs);

  let fixes_one = Jobs {
    head: (slow_report(&["held"]), vec![SLOW_STEP]),
    main: (slow_report(&["held", "repaired"]), vec![SLOW_STEP]),
  };
  let (verdict, repairs) = fixes_one.judge().await;
  assert!(verdict.new.is_empty());
  assert!(repairs);
}

#[test]
fn a_shared_failed_step_stays_inherited_when_another_step_fails() {
  let shared = Failed::Step("shared failure".to_string(), BTreeSet::new());
  let mut main = Reds::default();
  main.add("job", vec![shared.clone()]);
  let findings = ["shared failure", "head-only failure"].map(|step| Finding {
    check: "job".to_string(),
    failed: Some(Failed::Step(step.to_string(), BTreeSet::new())),
    url: Some("https://example.test/run/1".to_string()),
    cut_off: None,
  });

  let verdict = classify(&findings, &main);

  assert_eq!(verdict.new.len(), 1);
  assert_eq!(verdict.new[0].check, "job");
  assert_eq!(verdict.new[0].step.as_deref(), Some("head-only failure"));
}
