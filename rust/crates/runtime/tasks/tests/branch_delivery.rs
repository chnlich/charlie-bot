//! A repo implement task whose spec declares `## Delivery` `- branch`: the review prompt, the completion on an
//! approved published branch or on the base after a squash merge, the replay after a restart, and the blocked report
//! without an approval or with neither the branch nor the commit on the base.

#[allow(dead_code)]
mod process_guard;
mod recovery_support;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::event_types;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_store::control_events;
use charliebot_store::metadata::{TaskProfile, TaskSpec, TaskType};
use charliebot_store::run_records::{self, RunKind, RunOutcomeKind, RunRecord};
use charliebot_tasks::branch_delivery;
use charliebot_tasks::land::{LandOptions, STATE_APPROVED_NOT_LANDED};
use process_guard::ProcessGroupGuard;
use recovery_support::{
  Stack, SyntheticRepo, result_script, script_option, synthetic_run, task_spec_markdown,
};
use serde_json::{Value, json};

const ACCESS_KEY: &str = "synthetic-access-key";
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// A spec that declares the branch delivery.
fn branch_spec() -> String {
  format!("{}\n## Delivery\n- branch\n", task_spec_markdown("add marker"))
}

fn branch_task(repo: &Path) -> TaskSpec {
  TaskSpec {
    goal: branch_spec(),
    repo_path: Some(repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    ..TaskSpec::default()
  }
}

fn git(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
  let output = Command::new("git").arg("-C").arg(cwd).args(args).output()?;
  anyhow::ensure!(
    output.status.success(),
    "git {args:?} failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

async fn settle(
  awaited: &str,
  mut condition: impl FnMut() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
  let deadline = Instant::now() + TEST_DEADLINE;
  while !condition()? {
    anyhow::ensure!(Instant::now() < deadline, "{awaited} did not hold before the test deadline");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

async fn wait_for_run(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  session: &str,
  run: &str,
) -> anyhow::Result<()> {
  let mut tracked = false;
  settle(&format!("the end of run {run}"), || {
    if !tracked
      && let Some(pid) = stack.store().read_run_sync(session, run)?.and_then(|record| record.pid)
    {
      guard.track(pid);
      tracked = true;
    }
    Ok(
      run_records::terminal_outcome(&stack.run_events(session)?, run)?
        == Some(RunOutcomeKind::Success),
    )
  })
  .await
}

fn child_reports(stack: &Stack, parent_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .run_event_values(parent_id)?
      .into_iter()
      .filter(|event| event["type"].as_str() == Some(event_types::CHILD_REPORT))
      .collect(),
  )
}

/// The work run on *worktree*'s branch and its review run, both ended with success and no driver in this process: the
/// state a server restart finds when it replays the review's end.
async fn register_ended_work_and_review(
  stack: &Stack,
  worker_id: &str,
  repo: &SyntheticRepo,
  branch: &str,
  worktree: &Path,
) -> anyhow::Result<()> {
  let work = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    repo_path: Some(repo.repo.to_string_lossy().into_owned()),
    base_branch: Some("main".to_string()),
    branch_name: Some(branch.to_string()),
    worktree_path: Some(worktree.to_string_lossy().into_owned()),
    ..synthetic_run(worker_id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(work, &branch_spec()).await?;
  stack.record_terminal(worker_id, "run-work", RunOutcomeKind::Success).await?;
  let review = RunRecord {
    backend: Some("fake2".to_string()),
    model: Some("fake2-model".to_string()),
    review_of_run_id: Some("run-work".to_string()),
    ..synthetic_run(worker_id, "review-run", RunKind::Review)
  };
  stack.register(review).await?;
  stack.record_terminal(worker_id, "review-run", RunOutcomeKind::Success).await?;
  let events = stack.store().run_dir(worker_id, "review-run").join(run_records::RUN_EVENTS_NAME);
  fs::write(events, format!("{}\n", json!({"type": "result", "result": "review ok"})))?;
  Ok(())
}

/// The review run's `charliebot land` call of a branch delivery, made through the entry the CLI calls. The replay
/// after it completes the task on the approved branch, the base stays where it was, and a second replay adds nothing.
#[tokio::test]
#[ignore = "integration"]
async fn an_approved_branch_delivery_completes_without_moving_the_base_and_replays_once()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  // The landing venue reads an owner/repo path from origin's URL, which a bare directory path does not carry.
  git(&repo.repo, &["remote", "set-url", "origin", &format!("file://{}", repo.origin.display())])?;
  let stack = Stack::start("exit 0").await?;
  fs::write(stack.cfg.credentials_file(), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(branch_task(&repo.repo)))
    .await?;
  let branch = "task/branch-delivery";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic work commit"])?;
  let commit = git(&worktree, &["rev-parse", "HEAD"])?;
  let main_tip = git(&repo.origin, &["rev-parse", "refs/heads/main"])?;
  register_ended_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;

  let record = branch_delivery::deliver(
    &stack.features.hooks,
    stack.home.path(),
    &worker.id,
    &LandOptions::default(),
  )
  .await?;
  assert_eq!(
    (record.state.as_str(), record.sha.as_str()),
    (STATE_APPROVED_NOT_LANDED, commit.as_str())
  );

  stack.node_pass(&worker.id).await?;
  settle("the completed task", || Ok(stack.store().task_state(&worker.id)? == "completed")).await?;
  let close = stack
    .run_event_values(&worker.id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("the delivery closes the task")?;
  let refs: Vec<&str> =
    close["result_refs"].as_array().context("refs")?.iter().filter_map(Value::as_str).collect();
  assert!(refs.contains(&format!("approved:origin/{branch}@{commit}").as_str()), "{refs:?}");
  assert!(
    !refs.iter().any(|value| value.starts_with("landed:")),
    "a branch delivery claims no landing: {refs:?}"
  );
  assert_eq!(
    git(&repo.origin, &["rev-parse", "refs/heads/main"])?,
    main_tip,
    "the base branch does not move"
  );
  assert_eq!(git(&repo.origin, &["rev-parse", &format!("refs/heads/{branch}")])?, commit);
  settle("the child report", || Ok(child_reports(&stack, &manager.id)?.len() == 1)).await?;
  let report = &child_reports(&stack, &manager.id)?[0];
  assert_eq!(report["outcome"], "completed");
  let summary = report["summary"].as_str().context("the report has a summary")?;
  assert!(summary.starts_with("review ok\n"), "the review's conclusion leads: {summary}");
  assert!(
    summary.contains("approved, not landed: the task spec declares branch delivery"),
    "{summary}"
  );
  assert!(summary.contains("published on origin and main did not move"), "{summary}");

  // A second restart replays the same ended review run: the task is closed, so nothing is reported again.
  stack.node_pass(&worker.id).await?;
  assert_eq!(child_reports(&stack, &manager.id)?.len(), 1);
  assert_eq!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

/// A review that ends without the `charliebot land` call approved nothing. A task branch that someone pushed is not
/// an approval, so the replay reports blocked and names the missing record.
#[tokio::test]
#[ignore = "integration"]
async fn a_branch_delivery_without_the_reviews_approval_reports_blocked() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(branch_task(&repo.repo)))
    .await?;
  let branch = "task/branch-unapproved";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic work commit"])?;
  git(&worktree, &["push", "-q", "origin", branch])?;
  register_ended_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;

  stack.node_pass(&worker.id).await?;

  settle("the child report", || Ok(child_reports(&stack, &manager.id)?.len() == 1)).await?;
  let report = &child_reports(&stack, &manager.id)?[0];
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("the report has a summary")?;
  assert!(
    summary
      .contains("the task spec declares branch delivery, and the task holds no approval record"),
    "{summary}"
  );
  assert_ne!(stack.store().task_state(&worker.id)?, "completed");
  Ok(())
}

/// Approves a branch delivery whose work commit adds a file, so that a squash merge of the branch has a change to carry.
/// Returns the manager's id, the worker's id and the approved commit.
async fn approved_marker_delivery(
  stack: &Stack,
  repo: &SyntheticRepo,
  branch: &str,
) -> anyhow::Result<(String, String, String)> {
  // The landing venue reads an owner/repo path from origin's URL, which a bare directory path does not carry.
  git(&repo.repo, &["remote", "set-url", "origin", &format!("file://{}", repo.origin.display())])?;
  fs::write(stack.cfg.credentials_file(), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(branch_task(&repo.repo)))
    .await?;
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  fs::write(worktree.join("MARKER.md"), "marker\n")?;
  git(&worktree, &["add", "MARKER.md"])?;
  git(&worktree, &["commit", "-m", "synthetic marker"])?;
  let commit = git(&worktree, &["rev-parse", "HEAD"])?;
  register_ended_work_and_review(stack, &worker.id, repo, branch, &worktree).await?;
  let record = branch_delivery::deliver(
    &stack.features.hooks,
    stack.home.path(),
    &worker.id,
    &LandOptions::default(),
  )
  .await?;
  assert_eq!(
    (record.state.as_str(), record.sha.as_str()),
    (STATE_APPROVED_NOT_LANDED, commit.as_str())
  );
  Ok((manager.id, worker.id, commit))
}

/// INC-352: the pull request squash-merged the approved branch into a new commit of the base, and GitHub deleted the task
/// branch from origin. The replay completes the task, and the report names the merge commit that holds the change.
#[tokio::test]
#[ignore = "integration"]
async fn a_branch_delivery_squash_merged_by_its_pull_request_completes_the_task()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let branch = "task/branch-squash";
  let (manager_id, worker_id, commit) = approved_marker_delivery(&stack, &repo, branch).await?;
  git(&repo.repo, &["merge", "--squash", branch])?;
  git(&repo.repo, &["commit", "-m", "synthetic marker (#344)"])?;
  let merged = git(&repo.repo, &["rev-parse", "HEAD"])?;
  git(&repo.repo, &["push", "origin", "main"])?;
  git(&repo.repo, &["push", "origin", "--delete", branch])?;

  stack.node_pass(&worker_id).await?;
  settle("the completed task", || Ok(stack.store().task_state(&worker_id)? == "completed")).await?;
  let close = stack
    .run_event_values(&worker_id)?
    .into_iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
    .context("the delivery closes the task")?;
  let refs: Vec<&str> =
    close["result_refs"].as_array().context("refs")?.iter().filter_map(Value::as_str).collect();
  assert!(refs.contains(&format!("approved:origin/{branch}@{commit}").as_str()), "{refs:?}");
  settle("the child report", || Ok(child_reports(&stack, &manager_id)?.len() == 1)).await?;
  let report = &child_reports(&stack, &manager_id)?[0];
  assert_eq!(report["outcome"], "completed");
  let summary = report["summary"].as_str().context("the report has a summary")?;
  assert!(
    summary.contains(&format!("approved commit {commit} is on origin/main as {merged}")),
    "{summary}"
  );
  Ok(())
}

/// The task branch is gone and the approved commit is on neither origin's task branch nor the base: the replay stays
/// blocked and does not complete the task.
#[tokio::test]
#[ignore = "integration"]
async fn a_deleted_branch_delivery_whose_commit_is_not_on_the_base_stays_blocked()
-> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let stack = Stack::start("exit 0").await?;
  let branch = "task/branch-gone";
  let (manager_id, worker_id, commit) = approved_marker_delivery(&stack, &repo, branch).await?;
  git(&repo.repo, &["push", "origin", "--delete", branch])?;

  stack.node_pass(&worker_id).await?;
  settle("the child report", || Ok(child_reports(&stack, &manager_id)?.len() == 1)).await?;
  let report = &child_reports(&stack, &manager_id)?[0];
  assert_eq!(report["outcome"], "blocked");
  let summary = report["summary"].as_str().context("the report has a summary")?;
  assert!(
    summary.contains(&format!("the approved commit {commit} does not verify on origin/{branch}")),
    "{summary}"
  );
  assert!(summary.contains("and it is not on origin/main"), "{summary}");
  assert_ne!(stack.store().task_state(&worker_id)?, "completed");
  Ok(())
}

/// A live review of a branch delivery gets the branch step as its delivery step: it runs the spec's landing steps and
/// publishes the branch.
#[tokio::test]
#[ignore = "integration"]
async fn the_review_of_a_branch_delivery_is_told_to_publish_the_branch() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  let control = tempfile::tempdir()?;
  let gate = control.path().display();
  let work = format!(
    "touch '{gate}/started'; while [ ! -e '{gate}/release' ]; do /bin/sleep 0.01; done; {}",
    result_script("implemented")
  );
  let stack = Stack::start_with(
    vec![script_option("fake", &work), script_option("fake2", &result_script("review ok"))],
    vec!["fake".to_string(), "fake2".to_string()],
  )
  .await?;
  fs::write(stack.cfg.credentials_file(), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))?;
  stack.dispatch.set_executor(None);
  let worker =
    stack.node("worker", None, TaskProfile::Worker, Some(branch_task(&repo.repo))).await?;
  let guard = ProcessGroupGuard::new();
  let record = RunRecord {
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
    ..synthetic_run(&worker.id, "run-work", RunKind::Work)
  };
  stack.register_with_task_spec(record, &branch_spec()).await?;
  stack.adapter.launch(&worker.id, "run-work")?;
  settle("the gated work run's start", || Ok(control.path().join("started").exists())).await?;
  let worktree = stack
    .store()
    .read_run_sync(&worker.id, "run-work")?
    .and_then(|run| run.worktree_path)
    .context("the work run has a worktree")?;
  git(Path::new(&worktree), &["commit", "--allow-empty", "-m", "synthetic work"])?;
  fs::write(control.path().join("release"), "release")?;
  wait_for_run(&stack, &guard, &worker.id, "run-work").await?;
  let review_id = control_events::stable_run_id(&worker.id, "review:run-work:1");
  settle("the review run", || Ok(stack.store().read_run_sync(&worker.id, &review_id)?.is_some()))
    .await?;
  wait_for_run(&stack, &guard, &worker.id, &review_id).await?;

  let prompt =
    fs::read_to_string(stack.store().run_dir(&worker.id, &review_id).join("launch_prompt.md"))?;
  assert!(prompt.contains("`charliebot land` publishes the reviewed task branch"), "{prompt}");
  assert!(prompt.contains("writes nothing to the base branch"), "{prompt}");
  assert!(prompt.contains("`approved-not-landed`"), "{prompt}");
  assert!(
    prompt.contains(
      "first run each repository landing step that the spec names for this review, such as a repository-owned merge script, and then run `charliebot land`"
    ),
    "the named landing steps run before `charliebot land`: {prompt}"
  );
  assert!(
    prompt.contains(
      "When the spec names no such step, leave the base branch untouched and never merge into it."
    ),
    "an unnamed landing step leaves the base alone: {prompt}"
  );
  assert!(
    prompt.contains("Never push the base branch with `git` by hand."),
    "a hand push of the base stays forbidden: {prompt}"
  );
  assert!(
    prompt.contains(
      "When a named landing step fails, or your verdict is not clean and you cannot repair the defect, do not run `charliebot land`; end the run blocked and name the failure or defect."
    ),
    "a failed landing step ends the run blocked without the command: {prompt}"
  );
  assert!(
    !prompt.contains("`landed` and `landed-no-ci` complete"),
    "no base landing is offered: {prompt}"
  );
  Ok(())
}

/// A work run's `charliebot land` call of a branch delivery is refused before the delivery pushes anything: origin keeps
/// no task branch, and the base stays where it was. Only the task's review run may approve a branch.
#[tokio::test]
#[ignore = "integration"]
async fn a_work_run_token_refuses_a_branch_delivery_before_it_publishes() -> anyhow::Result<()> {
  let repo = SyntheticRepo::create()?;
  git(&repo.repo, &["remote", "set-url", "origin", &format!("file://{}", repo.origin.display())])?;
  let stack = Stack::start("exit 0").await?;
  fs::write(stack.cfg.credentials_file(), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))?;
  stack.dispatch.set_executor(None);
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  let worker = stack
    .node("worker", Some(&manager.id), TaskProfile::Worker, Some(branch_task(&repo.repo)))
    .await?;
  let branch = "task/branch-delivery-refused";
  let worktree = Path::new(&stack.cfg.paths.worktree_dir)
    .join(charliebot_tasks::git::git_worktree_dir_name(branch));
  repo.add_worktree(&worktree, branch)?;
  git(&worktree, &["commit", "--allow-empty", "-m", "synthetic work commit"])?;
  let main_tip = git(&repo.origin, &["rev-parse", "refs/heads/main"])?;
  register_ended_work_and_review(&stack, &worker.id, &repo, branch, &worktree).await?;
  let claims = RunTokenClaims {
    session_id: worker.id.clone(),
    run_id: "run-work".to_string(),
    agent: "worker".to_string(),
  };
  let token = run_token::sign_run_token(&claims, ACCESS_KEY)?;
  let options = LandOptions { caller_run_token: Some(token), ..LandOptions::default() };

  let Err(error) =
    branch_delivery::deliver(&stack.features.hooks, stack.home.path(), &worker.id, &options).await
  else {
    anyhow::bail!("a work run's delivery was not refused");
  };

  assert!(format!("{error:#}").contains("run-work refuses to land: its kind is work"), "{error:#}");
  assert_eq!(git(&repo.origin, &["for-each-ref", "--format=%(refname)", "refs/heads/task/"])?, "");
  assert_eq!(git(&repo.origin, &["rev-parse", "refs/heads/main"])?, main_tip);
  Ok(())
}
