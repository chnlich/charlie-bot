//! Fire routing of prompt tasks, the skips of a due fire, and the bound delegation's refusals, through the real
//! scheduler, the real registry readers, and the tasks router.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::config::GithubConfig;
use charliebot_core::event_types;
use charliebot_core::test_support::LogCapture;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::hooks::HostLogin;
use charliebot_services::hooks::ScheduledRoundLook;
use charliebot_store::metadata::{
  FORCE_PUSH_BRANCH_FIELD, LAST_RUN_STATUS, LAST_SCHEDULED_RUN, SessionMetadata,
  TASK_SCHEDULE_SLOTS, TaskProfile,
};
use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind, RunRecord};
use charliebot_store::{CompactValue, CreateTask, TaskCaller};
use charliebot_tasks::test_support::process_guard::ProcessGroupGuard;
use charliebot_tasks::test_support::recovery_support::{init_repo_with_origin, synthetic_git};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::config::ScheduledTaskConfig;
use crate::fire_runs::FireRuns;
use crate::fire_timing::next_wake;
use crate::rounds::{round_in_flight_scan, round_task_spec, scheduled_step_prompt};
use crate::scheduler::CronScheduler;
use crate::test_support::pending_inputs;
use crate::test_support::{
  GIT_PROGRAM_LOCK, HELD_ROUND_GOAL, KEYED_BACKEND_ID, NON_KEYED_BACKEND_ID, archive_task,
  auto_session, bound_delegate, bound_round_leaf, feature_context,
  feature_context_with_auto_login_hosts, feature_context_with_github,
  feature_context_with_login_hosts, feature_context_with_repo_root, install_execution,
  keyed_manager, manager, post_bound_delegation, repo_root, set_host_login, write_prompted_task,
  write_task,
};
use charliebot_store::cron_ids::round_request_id;
use charliebot_tasks::task_runtime::TaskRuntime;

const GATED_ALIAS: &str = "synthetic-login-host";
const KEYED_HOST: &str = "synthetic-keyed-host";
const FIRING: &str = "2026-11-18T03:00:00+00:00";

#[test]
fn scheduled_steps_require_and_validate_explicit_outputs() {
  let _git_lock = GIT_PROGRAM_LOCK.blocking_lock();
  assert!(scheduled_step_prompt("Run the scheduled step.", None).is_err());
  let none = "Run the scheduled step.\n\n## Expected Outputs\n- (none)\n";
  assert_eq!(scheduled_step_prompt(none, None).unwrap(), none);
  let explicit = "Run the scheduled step.\n\n## Expected Outputs\n- /synthetic/result.txt\n";
  assert_eq!(scheduled_step_prompt(explicit, None).unwrap(), explicit);
  let relative = "Run it.\n\n## Expected Outputs\n- artifacts/result.txt\n";
  assert!(scheduled_step_prompt(relative, None).is_err());
  assert!(
    scheduled_step_prompt("Run it.\n\n## Expected Outputs\n- ref:refs/tags/v1\n", None).is_err()
  );
}

#[test]
fn repo_owned_default_scheduled_prompts_declare_their_outputs() {
  let text = std::fs::read_to_string(repo_root().join("configs/cron.default.yaml")).unwrap();
  let defaults: Value = serde_yaml::from_str(&text).unwrap();
  for task in defaults[crate::seed::SCHEDULED_TASKS_KEY].as_array().unwrap() {
    let mut paths: Vec<&str> =
      task.get("prompt_file").and_then(Value::as_str).into_iter().collect();
    let steps = task.get("steps").and_then(Value::as_array).into_iter().flatten();
    for step in steps {
      paths.extend(step.get("prompt_file").and_then(Value::as_str));
    }
    for path in paths {
      let prompt = std::fs::read_to_string(repo_root().join(path)).unwrap();
      if let Err(error) = scheduled_step_prompt(&prompt, None) {
        panic!("{path} refuses to run as a scheduled step: {error}");
      }
    }
  }
}

/// The repo-owned prompts that the improve tasks, the rewrite scans and the taste task bind as `prompt_file` rounds.
/// A bound round's spec is its prompt with the session note under it, so each prompt passes the validator that the
/// bound route runs.
const BOUND_ROUND_PROMPTS: [&str; 8] = [
  "dev/improve/code_style.md",
  "dev/improve/dead_code.md",
  "dev/improve/decoupling.md",
  "dev/improve/perf.md",
  "dev/improve/rewrite-scan-perf.md",
  "dev/improve/rewrite-scan-ux.md",
  "dev/improve/ux.md",
  "prompts/cron/taste_extract/prompt.md",
];

#[test]
fn repo_owned_bound_round_prompts_pass_the_server_validator() {
  for path in BOUND_ROUND_PROMPTS {
    let prompt = std::fs::read_to_string(repo_root().join(path)).unwrap();
    let repo_task = scheduled_task_with_prompt(&prompt, Some("/synthetic/repo"));
    let repo_less_task = scheduled_task_with_prompt(&prompt, None);
    let specs = [
      round_task_spec(&repo_task, None),
      round_task_spec(&repo_task, Some("Synthetic session note.")),
      round_task_spec(&repo_less_task, None),
    ];
    for spec in specs {
      if let Err(error) =
        charliebot_tasks::expected_outputs::validate(&spec.goal, spec.repo_path.as_deref())
      {
        panic!("{path} refuses as a bound round: {error:#}");
      }
    }
  }
}

/// Every task spec the repository ships: each Markdown file under the prompt, direction-prompt, development cron and skill directories
/// that declares `## Expected Outputs`. A spec the validator refuses would stop its round after the next switch, so
/// each one passes the validator that the delegate route runs. The CLI-built specs have their own tests, one per
/// builder: the cold read, improve, scheduled step and switch probe.
#[test]
fn every_repo_shipped_task_spec_passes_the_validator() {
  let root = repo_root();
  let mut files = Vec::new();
  for directory in ["dev/cron", "dev/improve", "prompts", "skills"] {
    markdown_files(&root.join(directory), &mut files);
  }
  let mut checked = Vec::new();
  for path in files {
    let text = std::fs::read_to_string(&path).unwrap();
    if !text.lines().any(|line| line.trim_end() == "## Expected Outputs") {
      continue;
    }
    let relative = path.strip_prefix(&root).unwrap().display().to_string();
    if let Err(error) = charliebot_tasks::expected_outputs::validate(&text, root.to_str()) {
      panic!("{relative} refuses as a task spec: {error:#}");
    }
    checked.push(relative);
  }
  for shipped in [
    "dev/improve/ux.md",
    "prompts/cron/proactive_agent/prompt.md",
    "dev/cron/tenx_project/prompt.md",
    "prompts/source_check.md",
  ] {
    assert!(checked.iter().any(|path| path == shipped), "{shipped} was not checked: {checked:?}");
  }
}

/// Append every Markdown file under `dir`, recursively, to `found`.
fn markdown_files(dir: &Path, found: &mut Vec<PathBuf>) {
  for entry in std::fs::read_dir(dir).unwrap() {
    let path = entry.unwrap().path();
    if path.is_dir() {
      markdown_files(&path, found);
    } else if path.extension().and_then(|extension| extension.to_str()) == Some("md") {
      found.push(path);
    }
  }
}

/// A scheduled task whose `prompt` holds the text the loader reads from `prompt_file`, with `repo` if given.
fn scheduled_task_with_prompt(prompt: &str, repo: Option<&str>) -> ScheduledTaskConfig {
  serde_json::from_value(
    json!({"name": "synthetic-round", "cron": "* * * * *", "prompt": prompt, "repo": repo}),
  )
  .unwrap()
}

/// Tick the scheduler two minutes past the start, so a task that runs every minute is due once.
async fn tick(tasks: &Arc<TaskRuntime>) {
  let _features = Arc::clone(&tasks.features);
  tick_minutes_after_start(tasks, 2).await;
}

/// Tick the scheduler at its `minutes`th wake after now. The wakes follow the full minutes, so the fire of a task that
/// runs every minute is on time at any second of the clock. A task that runs every minute is due at a tick that is at
/// least a minute after its last fire, so two ticks that run in sequence need minutes that differ by one.
async fn tick_minutes_after_start(tasks: &Arc<TaskRuntime>, minutes: i64) {
  let _features = Arc::clone(&tasks.features);
  let scheduler = CronScheduler::new(Arc::clone(tasks), FireRuns::default());
  scheduler.tick_at(wake_after_now(minutes)).await.unwrap();
  scheduler.wait_for_handlers().await;
}

/// The scheduler's `minutes`th wake after now.
fn wake_after_now(minutes: i64) -> DateTime<Utc> {
  next_wake(None, Utc::now()) + chrono::Duration::minutes(minutes - 1)
}

/// The events of `session_id` of one type.
fn events_of(features: &FeatureContext, session_id: &str, kind: &str) -> Vec<CompactValue> {
  features
    .store
    .load_all_facts(session_id)
    .unwrap()
    .into_iter()
    .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some(kind))
    .collect()
}

fn text_of(event: &CompactValue, key: &str) -> String {
  event.get(key).and_then(CompactValue::as_str).unwrap_or_default().to_string()
}

/// A prompt task of the bound session `node_id` that runs every minute, from the task file.
fn prompt_task(
  features: &FeatureContext,
  name: &str,
  node_id: &str,
  repo: Option<&str>,
) -> ScheduledTaskConfig {
  let mut body =
    json!({"cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node_id});
  if let Some(repo) = repo {
    body["repo"] = Value::String(repo.to_string());
  }
  written_prompt_task(features, name, &body)
}

/// A prompt task of the bound session `node_id` that runs every minute and names `host` as its `improve_host`.
fn keyed_prompt_task(
  features: &FeatureContext,
  name: &str,
  node_id: &str,
  host: &str,
) -> ScheduledTaskConfig {
  let body = json!({
    "cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node_id,
    "improve_host": host,
  });
  written_prompt_task(features, name, &body)
}

/// Write the task file `name` with `body` and its prompt, and return the task as the loader reads it.
fn written_prompt_task(features: &FeatureContext, name: &str, body: &Value) -> ScheduledTaskConfig {
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_prompted_task(&home, name, body);
  crate::loader::read_snapshot(features, &features.config.get().unwrap())
    .unwrap()
    .tasks
    .into_iter()
    .find(|task| task.name == name)
    .expect("the written task loads")
}

/// Let `KEYED_HOST` answer ok, so a keyed round is not held for approval.
fn keyed_host_answers_ok(features: &FeatureContext) {
  let home = features.config.get().unwrap().charliebot_home.clone();
  set_host_login(
    &home,
    HostLogin {
      alias: KEYED_HOST.to_string(),
      status: "ok".to_string(),
      detail: "Synthetic login check".to_string(),
      last_change_at: "2026-11-18T00:00:00+00:00".to_string(),
      awaits_approval: false,
    },
  );
}

/// The queued work run a round registers on its leaf, named by `request_tag`.
fn queued_run_record(session_id: &str, request_tag: &str) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: charliebot_store::control_events::stable_run_id(session_id, request_tag),
    session_id: session_id.to_string(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("synthetic".to_string()),
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  }
}

/// A round of `task` that is queued in `node`: a worker leaf named by the round's request id, with a registered run
/// that has not launched. The run is live, so the round is in flight.
async fn queued_round(
  tasks: &Arc<TaskRuntime>,
  task: &ScheduledTaskConfig,
  node: &SessionMetadata,
) -> String {
  let features = Arc::clone(&tasks.features);
  let leaf = features
    .store
    .create_task(
      CreateTask {
        request_id: round_request_id(&task.name, FIRING),
        task_parent_id: Some(node.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(round_task_spec(task, None)),
        name: None,
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  let run = queued_run_record(&leaf.id, "synthetic-queued:work");
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &leaf.id, run, None).await.unwrap();
  leaf.id
}

/// A child of `node` that `task`'s round created, whose one run has ended: the round look reads its records and
/// facts but finds no live run.
async fn ended_round_child(
  features: &FeatureContext,
  node: &SessionMetadata,
  task: &ScheduledTaskConfig,
  firing: &str,
) -> String {
  let leaf = features
    .store
    .create_task(
      CreateTask {
        request_id: round_request_id(&task.name, firing),
        task_parent_id: Some(node.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(round_task_spec(task, None)),
        name: None,
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  let run = queued_run_record(&leaf.id, "synthetic-ended:work");
  let run_id = run.id.clone();
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &leaf.id, run, None).await.unwrap();
  features
    .store
    .record_finish_locked(guard, &leaf.id, &run_id, RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  leaf.id
}

#[tokio::test]
async fn a_prompt_task_with_a_repo_fires_its_trigger_into_the_bound_session_with_the_round_template()
 {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-routing-node").await.unwrap();
  let _task = prompt_task(&features, "synthetic-routing-repo", &node.id, Some("/synthetic/repo"));

  tick(&tasks).await;

  let inputs = pending_inputs(&tasks, &node.id);
  assert_eq!(inputs.len(), 1, "one trigger input");
  assert!(text_of(&inputs[0], "id").starts_with("cron:synthetic-routing-repo:"));
  let content = text_of(&inputs[0], "content");
  let template =
    std::fs::read_to_string(repo_root().join("prompts/cron/session/round.md")).unwrap();
  assert_eq!(content, format!("task: synthetic-routing-repo\n{template}"));
  assert!(features.store.child_ids(&node.id).unwrap().is_empty(), "the fire starts no worker");
}

#[tokio::test]
async fn a_prompt_task_without_a_repo_gets_the_repo_less_template() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-routing-repo-less-node").await.unwrap();
  let _task = prompt_task(&features, "synthetic-routing-repo-less", &node.id, None);

  tick(&tasks).await;

  let inputs = pending_inputs(&tasks, &node.id);
  assert_eq!(inputs.len(), 1);
  let template =
    std::fs::read_to_string(repo_root().join("prompts/cron/session/repo_less.md")).unwrap();
  assert_eq!(
    text_of(&inputs[0], "content"),
    format!("task: synthetic-routing-repo-less\n{template}")
  );
}

#[tokio::test]
async fn a_master_task_fire_sends_its_own_prompt_without_a_template() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-routing-master-node").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_prompted_task(
    &home,
    "synthetic-routing-master",
    &json!({"cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node.id, "mode": "master"}),
  );

  tick(&tasks).await;

  let inputs = pending_inputs(&tasks, &node.id);
  assert_eq!(inputs.len(), 1);
  assert_eq!(text_of(&inputs[0], "content"), format!("{HELD_ROUND_GOAL}\n"));
}

#[tokio::test]
async fn an_unreadable_template_posts_an_error_records_a_skip_and_starts_no_worker() {
  let checkout = tempfile::tempdir().unwrap();
  let (_home, tasks) = feature_context_with_repo_root(checkout.path());
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-unreadable-node").await.unwrap();
  let task = prompt_task(&features, "synthetic-unreadable", &node.id, Some("/synthetic/repo"));

  tick(&tasks).await;

  let template = checkout.path().join("prompts/cron/session/round.md");
  let errors = events_of(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert_eq!(errors.len(), 1, "one error event in the bound session");
  assert!(
    text_of(&errors[0], "content")
      .contains(&format!("prompt template unreadable: {}", template.display()))
  );
  let skips = events_of(&features, &node.id, event_types::SCHEDULED_RUN_SKIPPED);
  assert_eq!(skips.len(), 1);
  assert_eq!(
    text_of(&skips[0], "reason"),
    format!("prompt template unreadable: {}", template.display())
  );
  assert!(pending_inputs(&tasks, &node.id).is_empty(), "no trigger input is queued");
  assert!(features.store.child_ids(&node.id).unwrap().is_empty(), "no worker starts");
  let node = features.store.get_session(&node.id).await.unwrap().unwrap();
  let slot = &node.extra[TASK_SCHEDULE_SLOTS][&task.name];
  assert_eq!(slot[LAST_RUN_STATUS], "skipped");
  assert!(
    slot[LAST_SCHEDULED_RUN].is_string(),
    "the skipped fire advances the scheduled slot: {slot}"
  );
}

#[ignore = "integration"]
#[tokio::test]
async fn a_fire_after_a_skip_admits_its_input_and_the_slot_reads_delivered_at_its_own_time() {
  let checkout = tempfile::tempdir().unwrap();
  let (_home, tasks) = feature_context_with_repo_root(checkout.path());
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-skip-then-deliver-node").await.unwrap();
  let task =
    prompt_task(&features, "synthetic-skip-then-deliver", &node.id, Some("/synthetic/repo"));
  let template = checkout.path().join("prompts/cron/session/round.md");

  // The template is missing, so the first due fire is skipped.
  tick_minutes_after_start(&tasks, 2).await;
  assert!(pending_inputs(&tasks, &node.id).is_empty());
  let session = features.store.get_session(&node.id).await.unwrap().unwrap();
  let skipped = session.extra[TASK_SCHEDULE_SLOTS][&task.name].clone();
  assert_eq!(skipped[LAST_RUN_STATUS], "skipped");

  // The template is back, so the next due fire admits its input. The slot then reads delivered, at that fire's time.
  std::fs::create_dir_all(template.parent().unwrap()).unwrap();
  std::fs::write(&template, "Synthetic round template.\n").unwrap();
  tick_minutes_after_start(&tasks, 3).await;
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the delivered fire queues its input");
  let session = features.store.get_session(&node.id).await.unwrap().unwrap();
  let delivered = session.extra[TASK_SCHEDULE_SLOTS][&task.name].clone();
  assert_eq!(delivered[LAST_RUN_STATUS], "delivered", "{delivered}");
  let fired_at = |slot: &Value| {
    DateTime::parse_from_rfc3339(slot[LAST_SCHEDULED_RUN].as_str().unwrap()).unwrap()
  };
  assert!(fired_at(&delivered) > fired_at(&skipped), "{delivered} is not later than {skipped}");
}

#[tokio::test]
async fn a_queued_trigger_input_of_the_task_skips_the_due_fire_and_another_tasks_input_does_not() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-t1-input-node").await.unwrap();
  let _first = prompt_task(&features, "synthetic-t1-first", &node.id, Some("/synthetic/repo"));
  tick_minutes_after_start(&tasks, 2).await;
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1);

  // The same task is due again while its trigger input is still queued: the fire is skipped with the input's reason.
  tick_minutes_after_start(&tasks, 3).await;
  let skips = events_of(&features, &node.id, event_types::SCHEDULED_RUN_SKIPPED);
  assert_eq!(skips.len(), 1);
  assert!(
    text_of(&skips[0], "reason").starts_with("previous round still running (input "),
    "{skips:?}"
  );
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the skipped fire queues no input");

  // Another task of the same session is not blocked by the first task's input.
  let _second = prompt_task(&features, "synthetic-t1-second", &node.id, Some("/synthetic/repo"));
  tick(&tasks).await;
  let names: Vec<String> =
    pending_inputs(&tasks, &node.id).iter().map(|event| text_of(event, "id")).collect();
  assert!(names.iter().any(|name| name.starts_with("cron:synthetic-t1-second:")), "{names:?}");
}

#[tokio::test]
async fn an_open_round_of_the_task_skips_its_due_fire_and_another_tasks_open_round_does_not() {
  let log = LogCapture::default();
  let _log_guard = log.install();
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-t1-round-node").await.unwrap();
  let busy = prompt_task(&features, "synthetic-t1-busy", &node.id, Some("/synthetic/repo"));
  let idle = prompt_task(&features, "synthetic-t1-idle", &node.id, Some("/synthetic/repo"));
  let busy_leaf = queued_round(&tasks, &busy, &node).await;

  tick(&tasks).await;

  let skips = events_of(&features, &node.id, event_types::SCHEDULED_RUN_SKIPPED);
  assert_eq!(skips.len(), 1, "only the task with an open round skips: {skips:?}");
  assert_eq!(text_of(&skips[0], "task"), "synthetic-t1-busy");
  assert_eq!(text_of(&skips[0], "reason"), format!("previous round still running ({busy_leaf})"));
  let inputs: Vec<String> =
    pending_inputs(&tasks, &node.id).iter().map(|event| text_of(event, "id")).collect();
  assert_eq!(inputs.len(), 1, "{inputs:?}");
  assert!(inputs[0].starts_with(&format!("cron:{}:", idle.name)), "{inputs:?}");
  // The server log carries the same skip with the fire's task, due time and reason, one line for the one skipped fire.
  let text = log.text();
  let lines: Vec<&str> =
    text.lines().filter(|line| line.contains("scheduled_fire_skipped")).collect();
  assert_eq!(lines.len(), 1, "{text}");
  assert!(
    lines[0].contains("task=\"synthetic-t1-busy\"") && lines[0].contains(" due=\""),
    "{text}"
  );
  assert!(
    lines[0].contains(&format!("reason=\"previous round still running ({busy_leaf})\"")),
    "{text}"
  );
}

#[tokio::test]
async fn an_archived_binding_skips_each_due_fire_and_advances_the_slot() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-archived-node").await.unwrap();
  let _task = prompt_task(&features, "synthetic-archived", &node.id, Some("/synthetic/repo"));
  archive_task(&features, &node.id).await;

  tick(&tasks).await;

  let skips = events_of(&features, &node.id, event_types::SCHEDULED_RUN_SKIPPED);
  assert_eq!(skips.len(), 1, "one skip for the due fire");
  assert_eq!(text_of(&skips[0], "reason"), "binding unavailable: archived");
  assert!(
    pending_inputs(&tasks, &node.id).is_empty(),
    "no trigger input is queued into the archived session"
  );
  assert!(
    events_of(&features, &node.id, event_types::ASSISTANT_ERROR).is_empty(),
    "no error per tick"
  );
}

#[tokio::test]
async fn a_round_queued_before_a_restart_skips_the_due_fire_on_a_fresh_scheduler() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-restart-node").await.unwrap();
  let task = prompt_task(&features, "synthetic-restart", &node.id, Some("/synthetic/repo"));
  let previous_version_request_id = format!("cron:{}:{FIRING}:leaf", task.name);
  assert_eq!(round_request_id(&task.name, FIRING), previous_version_request_id);
  let leaf = queued_round(&tasks, &task, &node).await;

  // A fresh scheduler holds no state of the first one: the skip reads the persisted round only.
  CronScheduler::new(Arc::clone(&tasks), FireRuns::default())
    .tick_at(wake_after_now(2))
    .await
    .unwrap();

  let skips = events_of(&features, &node.id, event_types::SCHEDULED_RUN_SKIPPED);
  assert_eq!(skips.len(), 1);
  assert_eq!(text_of(&skips[0], "reason"), format!("previous round still running ({leaf})"));
}

#[tokio::test]
async fn a_bound_delegation_refuses_a_task_that_names_another_session_or_no_known_task() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-refuse-node").await.unwrap();
  let other = manager(&features, "synthetic-refuse-other").await.unwrap();
  let _task = prompt_task(&features, "synthetic-refuse-owner", &other.id, Some("/synthetic/repo"));

  let (status, _) = bound_delegate(&tasks, &node.id, "synthetic-refuse-missing", "").await;
  assert_eq!(status, StatusCode::NOT_FOUND);
  let (status, _) = bound_delegate(&tasks, &node.id, "synthetic-refuse-owner", "").await;
  assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_bound_delegation_requires_expected_outputs_in_the_prompt_or_note() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-expected-outputs-node").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  let prompt = home.join("synthetic-note-only-prompt.md");
  std::fs::write(&prompt, "Run the scheduled check.").unwrap();
  write_task(
    &home,
    "synthetic-note-only",
    &json!({
      "cron": "* * * * *",
      "enabled": true,
      "timezone": "UTC",
      "session_id": node.id,
      "repo": "/synthetic/repo",
      "prompt_file": prompt.display().to_string()
    }),
  );

  let (status, body) = bound_delegate(&tasks, &node.id, "synthetic-note-only", "").await;
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert!(body["detail"].as_str().unwrap().contains("declare it in the prompt file or --note"));
  assert!(features.store.child_ids(&node.id).unwrap().is_empty());

  let note = "## Expected Outputs\n- (none)";
  let (status, body) = bound_delegate(&tasks, &node.id, "synthetic-note-only", note).await;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(features.store.child_ids(&node.id).unwrap().len(), 1);
}

/// A bound delegation carries the force-push grant onto its round's task, and a round that the scheduler fires without
/// the parameter has none. A grant on a repo-less round is refused before any worker is created.
#[tokio::test]
#[ignore = "integration"]
async fn a_bound_delegation_stores_the_force_push_grant_and_a_repo_less_round_refuses_it() {
  let _git_lock = GIT_PROGRAM_LOCK.lock().await;
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-grant-node").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  let prompt = home.join("synthetic-grant-prompt.md");
  std::fs::write(&prompt, "Run the scheduled sync.\n\n## Expected Outputs\n- (none)").unwrap();
  write_task(
    &home,
    "synthetic-grant",
    &json!({
      "cron": "* * * * *",
      "enabled": true,
      "timezone": "UTC",
      "session_id": node.id,
      "repo": "/synthetic/repo",
      "prompt_file": prompt.display().to_string()
    }),
  );

  let granted = json!({
    "session_id": node.id,
    "description": "",
    (charliebot_tasks::routes::DELEGATE_BOUND_TASK_FIELD): "synthetic-grant",
    (FORCE_PUSH_BRANCH_FIELD): "sync/example-main",
  });
  let (status, body) = post_bound_delegation(&tasks, granted).await;
  assert_eq!(status, StatusCode::OK, "{body}");
  let leaf_id = body["session_id"].as_str().unwrap().to_string();
  let leaf = features.store.get_session(&leaf_id).await.unwrap().unwrap();
  assert_eq!(
    leaf.task.as_ref().and_then(|spec| spec.force_push_branch.as_deref()),
    Some("sync/example-main")
  );
  let fired = scheduled_task_with_prompt("Run the scheduled sync.", Some("/synthetic/repo"));
  assert_eq!(round_task_spec(&fired, None).force_push_branch, None);

  write_task(
    &home,
    "synthetic-grant-repo-less",
    &json!({
      "cron": "* * * * *",
      "enabled": true,
      "timezone": "UTC",
      "session_id": node.id,
      "prompt_file": prompt.display().to_string()
    }),
  );
  let repo_less = json!({
    "session_id": node.id,
    "description": "",
    (charliebot_tasks::routes::DELEGATE_BOUND_TASK_FIELD): "synthetic-grant-repo-less",
    (FORCE_PUSH_BRANCH_FIELD): "sync/example-main",
  });
  let (status, body) = post_bound_delegation(&tasks, repo_less).await;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body["detail"].as_str().unwrap().contains("--force-push-branch"), "{body}");
  assert_eq!(
    features.store.child_ids(&node.id).unwrap().len(),
    1,
    "the refused round creates no worker"
  );
}

/// A bound round's grant on the default branch of an unlisted repository is refused before any worker is created.
#[tokio::test]
#[ignore = "integration"]
async fn a_bound_delegation_refuses_a_grant_on_an_unlisted_repositorys_default_branch() {
  let _git_lock = GIT_PROGRAM_LOCK.lock().await;
  let (_home, tasks) = feature_context_with_github(GithubConfig {
    direct_land_repos: Some(Vec::new()),
    ..GithubConfig::default()
  });
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-default-node").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  let (repo, _origin) = init_repo_with_origin(&home).unwrap();
  let prompt = home.join("synthetic-default-prompt.md");
  std::fs::write(&prompt, "Run the scheduled sync.\n\n## Expected Outputs\n- (none)").unwrap();
  write_task(
    &home,
    "synthetic-default",
    &json!({
      "cron": "* * * * *",
      "enabled": true,
      "timezone": "UTC",
      "session_id": node.id,
      "repo": repo.display().to_string(),
      "prompt_file": prompt.display().to_string()
    }),
  );

  let granted = json!({
    "session_id": node.id,
    "description": "",
    (charliebot_tasks::routes::DELEGATE_BOUND_TASK_FIELD): "synthetic-default",
    (FORCE_PUSH_BRANCH_FIELD): "main",
  });
  let (status, body) = post_bound_delegation(&tasks, granted).await;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body["detail"].as_str().unwrap().contains("github.direct_land_repos"), "{body}");
  assert!(features.store.child_ids(&node.id).unwrap().is_empty());
}

/// A round starts on origin's default branch; where the config retires that branch, the round is refused before any
/// worker is created.
#[tokio::test]
#[ignore = "integration"]
async fn a_bound_delegation_refuses_a_retired_default_branch() {
  let _git_lock = GIT_PROGRAM_LOCK.lock().await;
  let (_home, tasks) = feature_context_with_github(GithubConfig {
    retired_branches: [("acme/widget".into(), [("main".into(), "new/main".into())].into())].into(),
    ..GithubConfig::default()
  });
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-retired-node").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  let (repo, origin) = init_repo_with_origin(&home).unwrap();
  // The configured URL names GitHub; the rewrite keeps every fetch on the synthetic origin.
  let github = "https://github.com/acme/widget.git";
  synthetic_git(&repo, &["config", "remote.origin.url", github]).unwrap();
  synthetic_git(&repo, &["config", &format!("url.{}.insteadOf", origin.display()), github])
    .unwrap();
  let prompt = home.join("synthetic-retired-prompt.md");
  std::fs::write(&prompt, "Run the scheduled sync.\n\n## Expected Outputs\n- (none)").unwrap();
  write_task(
    &home,
    "synthetic-retired",
    &json!({
      "cron": "* * * * *",
      "enabled": true,
      "timezone": "UTC",
      "session_id": node.id,
      "repo": repo.display().to_string(),
      "prompt_file": prompt.display().to_string()
    }),
  );

  let request = json!({
    "session_id": node.id,
    "description": "",
    (charliebot_tasks::routes::DELEGATE_BOUND_TASK_FIELD): "synthetic-retired",
  });
  let (status, body) = post_bound_delegation(&tasks, request).await;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body["detail"].as_str().unwrap().contains("new/main"), "{body}");
  assert!(features.store.child_ids(&node.id).unwrap().is_empty());
}

#[tokio::test]
async fn a_bound_delegation_refuses_a_master_steps_or_handler_task_and_a_note_on_a_repo_less_task()
{
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-kind-node").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_prompted_task(
    &home,
    "synthetic-kind-master",
    &json!({"cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node.id, "mode": "master"}),
  );
  write_task(
    &home,
    "synthetic-kind-handler",
    &json!({"cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node.id, "handler": "synthetic_handler"}),
  );
  let step_prompt = home.join("synthetic-kind-step.md");
  std::fs::write(&step_prompt, "Run the first step.").unwrap();
  write_task(
    &home,
    "synthetic-kind-steps",
    &json!({
      "cron": "* * * * *",
      "enabled": true,
      "timezone": "UTC",
      "session_id": node.id,
      "steps": [{"name": "first", "prompt_file": step_prompt.display().to_string()}]
    }),
  );
  let _repo_less = prompt_task(&features, "synthetic-kind-repo-less", &node.id, None);

  for name in ["synthetic-kind-master", "synthetic-kind-steps", "synthetic-kind-handler"] {
    let (status, _) = bound_delegate(&tasks, &node.id, name, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
  }
  let (status, body) = bound_delegate(&tasks, &node.id, "synthetic-kind-repo-less", "a note").await;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(
    features.store.child_ids(&node.id).unwrap().is_empty(),
    "a refused delegation writes no child session"
  );
}

#[tokio::test]
async fn a_bound_delegation_is_refused_while_a_round_is_in_flight_and_while_the_host_awaits_approval()
 {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-inflight-node").await.unwrap();
  let task = prompt_task(&features, "synthetic-inflight", &node.id, Some("/synthetic/repo"));
  let leaf = queued_round(&tasks, &task, &node).await;

  let (status, body) = bound_delegate(&tasks, &node.id, "synthetic-inflight", "").await;
  assert_eq!(status, StatusCode::CONFLICT);
  assert!(body["detail"].as_str().unwrap().contains(&leaf), "{body}");
  assert_eq!(
    features.store.child_ids(&node.id).unwrap(),
    vec![leaf],
    "the refusal starts no second worker"
  );

  let (_gated_home, gated_tasks) = feature_context_with_login_hosts(&[GATED_ALIAS]);
  let gated_features = Arc::clone(&gated_tasks.features);
  let gated_node = keyed_manager(&gated_features, "synthetic-gated-node").await.unwrap();
  let gated_home = gated_features.config.get().unwrap().charliebot_home.clone();
  set_host_login(
    &gated_home,
    HostLogin {
      alias: GATED_ALIAS.to_string(),
      status: "needs-interactive-auth".to_string(),
      detail: "Synthetic login check".to_string(),
      last_change_at: "2026-11-18T00:00:00+00:00".to_string(),
      awaits_approval: true,
    },
  );
  let _gated_task = gated_prompt_task(&gated_features, &gated_node.id);
  let (status, body) = bound_delegate(&gated_tasks, &gated_node.id, "synthetic-gated", "").await;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  assert!(body["detail"].as_str().unwrap().contains("needs-interactive-auth"), "{body}");
  assert!(gated_features.store.child_ids(&gated_node.id).unwrap().is_empty());
}

fn gated_prompt_task(features: &FeatureContext, node_id: &str) -> ScheduledTaskConfig {
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_prompted_task(
    &home,
    "synthetic-gated",
    &json!({"cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node_id, "improve_host": GATED_ALIAS}),
  );
  crate::loader::read_snapshot(features, &features.config.get().unwrap())
    .unwrap()
    .tasks
    .into_iter()
    .find(|task| task.name == "synthetic-gated")
    .expect("the gated task loads")
}

#[tokio::test]
#[ignore = "integration"]
async fn a_bound_delegation_starts_a_round_whose_worker_is_named_by_its_round_request_id() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-bound-round-node").await.unwrap();
  let task = prompt_task(&features, "synthetic-bound-round", &node.id, Some("/synthetic/repo"));

  let (leaf, run) = bound_round_leaf(&tasks, &task, "Synthetic session note").await;

  assert_eq!(leaf.task_parent_id.as_deref(), Some(node.id.as_str()));
  let spec = leaf.task.as_ref().unwrap();
  assert!(spec.goal.contains("## Session note\n\nSynthetic session note"), "{}", spec.goal);
  assert_eq!(spec.base_branch, None);
  assert_eq!(spec.task_type, None);
  assert_eq!(spec.improve_host, None, "a task file without the key starts a round with none");
  assert_eq!(run.kind, RunKind::Work);
  let created = features.store.load_all_facts(&leaf.id).unwrap();
  let request_id = created
    .iter()
    .find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::TASK_CREATED)
    })
    .and_then(|event| event.get("request_id"))
    .and_then(CompactValue::as_str)
    .unwrap()
    .to_string();
  assert!(
    request_id.starts_with("cron:synthetic-bound-round:") && request_id.ends_with(":leaf"),
    "{request_id}"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn two_concurrent_bound_delegations_of_one_task_start_one_worker_and_refuse_the_other() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-concurrent-node").await.unwrap();
  // A repo-less task: its round needs no worktree, and its prompt holds the worker's process open long enough for the
  // second delegation to meet it in flight.
  let _task = prompt_task(&features, "synthetic-concurrent", &node.id, None);
  let processes = ProcessGroupGuard::new();

  let (first, second) = tokio::join!(
    bound_delegate(&tasks, &node.id, "synthetic-concurrent", ""),
    bound_delegate(&tasks, &node.id, "synthetic-concurrent", ""),
  );
  let mut statuses = [first.0, second.0];
  statuses.sort();
  assert_eq!(
    statuses,
    [StatusCode::OK, StatusCode::CONFLICT],
    "one starts the round, the other is refused"
  );
  let accepted = if first.0 == StatusCode::OK { &first.1 } else { &second.1 };
  let child = accepted["session_id"].as_str().expect("the accepted delegation names its worker");

  // The held prompt keeps the run live; track its process so the test ends even on a later failure.
  let pid = tokio::time::timeout(std::time::Duration::from_secs(15), async {
    loop {
      if let Some(pid) =
        features.store.list_run_records_sync(child).unwrap().first().and_then(|run| run.pid)
      {
        return pid;
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the accepted round launches its process");
  processes.track(pid);
  assert_eq!(
    features.store.child_ids(&node.id).unwrap(),
    vec![child.to_string()],
    "exactly one worker exists"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_bound_delegation_reads_no_run_records_under_the_control_lock() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-lockreads-node").await.unwrap();
  let task = prompt_task(&features, "synthetic-lockreads", &node.id, None);
  // Children whose rounds have all ended: the look reads their records and facts; the lock reads none of them.
  let mut ended_children = Vec::new();
  for index in 0..8 {
    ended_children
      .push(ended_round_child(&features, &node, &task, &format!("{FIRING}-{index}")).await);
  }
  let processes = ProcessGroupGuard::new();
  let _ = features.store.take_control_lock_run_read_sessions();
  let reads_before = features.store.run_record_read_count();

  let (status, body) = bound_delegate(&tasks, &node.id, "synthetic-lockreads", "").await;

  assert_eq!(status, StatusCode::OK, "{body}");
  let child = body["session_id"].as_str().expect("the delegation names its worker").to_string();
  // The accepted round's process is tracked so the test ends even on a later failure.
  let pid = tokio::time::timeout(std::time::Duration::from_secs(15), async {
    loop {
      if let Some(pid) =
        features.store.list_run_records_sync(&child).unwrap().first().and_then(|run| run.pid)
      {
        return pid;
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the accepted round launches its process");
  processes.track(pid);
  let locked_sessions = features.store.take_control_lock_run_read_sessions();
  assert!(
    locked_sessions.iter().all(|session| !ended_children.contains(session)),
    "run records of the ended children were read under the control lock: {locked_sessions:?}"
  );
  assert!(
    features.store.run_record_read_count() - reads_before > 0,
    "the look read the ended children's records before the lock"
  );
}

#[tokio::test]
async fn a_round_created_between_the_bound_look_and_the_lock_is_refused_under_it() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-scan-node").await.unwrap();
  let task = prompt_task(&features, "synthetic-scan", &node.id, None);
  let look = round_in_flight_scan(&features, "synthetic-scan", &node.id).unwrap();
  let ScheduledRoundLook::Clear(recheck) = look else {
    panic!("no round is in flight at the look")
  };
  // Another round of the same task is created before the delegate takes the lock.
  let leaf = queued_round(&tasks, &task, &node).await;
  let guard =
    features.store.control_lock_after_tree_index_with_facts(&[node.id.as_str()]).await.unwrap();
  let worker = recheck.recheck(&features).unwrap();
  drop(guard);
  assert_eq!(worker.as_deref(), Some(leaf.as_str()), "the recheck refuses the second round");
  assert_eq!(
    features.store.child_ids(&node.id).unwrap(),
    vec![leaf],
    "the recheck starts no second worker"
  );
}

#[tokio::test]
async fn a_new_live_run_on_an_old_round_between_the_bound_look_and_the_lock_is_refused_under_it() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-revived-node").await.unwrap();
  let task = prompt_task(&features, "synthetic-revived", &node.id, None);
  // The old round's run has ended, so the look finds no round in flight.
  let leaf = ended_round_child(&features, &node, &task, FIRING).await;
  let look = round_in_flight_scan(&features, "synthetic-revived", &node.id).unwrap();
  let ScheduledRoundLook::Clear(recheck) = look else {
    panic!("the ended round is not in flight at the look")
  };
  // The old round gets a new live run before the delegate takes the lock.
  let run = queued_run_record(&leaf, "synthetic-revived:work");
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &leaf, run, None).await.unwrap();
  drop(guard);
  let guard =
    features.store.control_lock_after_tree_index_with_facts(&[node.id.as_str()]).await.unwrap();
  let worker = recheck.recheck(&features).unwrap();
  drop(guard);
  assert_eq!(worker.as_deref(), Some(leaf.as_str()), "the recheck refuses the revived round");
  assert_eq!(
    features.store.child_ids(&node.id).unwrap(),
    vec![leaf],
    "the recheck starts no second worker"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_bound_delegation_of_a_keyed_task_starts_a_round_whose_spec_names_the_host() {
  let (_home, tasks) = feature_context_with_login_hosts(&[KEYED_HOST]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  keyed_host_answers_ok(&features);
  let node = keyed_manager(&features, "synthetic-keyed-delegation-node").await.unwrap();
  let task = keyed_prompt_task(&features, "synthetic-keyed-delegation", &node.id, KEYED_HOST);

  let (leaf, _run) = bound_round_leaf(&tasks, &task, "").await;

  assert_eq!(leaf.task.as_ref().and_then(|spec| spec.improve_host.as_deref()), Some(KEYED_HOST));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_round_that_a_fire_starts_through_the_session_carries_the_improve_host() {
  let (_home, tasks) = feature_context_with_login_hosts(&[KEYED_HOST]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  keyed_host_answers_ok(&features);
  let node = keyed_manager(&features, "synthetic-keyed-fire-node").await.unwrap();
  let _task = keyed_prompt_task(&features, "synthetic-keyed-fire", &node.id, KEYED_HOST);

  tick(&tasks).await;
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the fire reaches the bound session");

  // The session's turn answers the trigger by delegating the task's round, as its round template asks.
  let (status, body) = bound_delegate(&tasks, &node.id, "synthetic-keyed-fire", "").await;
  assert_eq!(status, StatusCode::OK, "{body}");
  let leaf_id = body["session_id"].as_str().expect("the response names the worker");
  let leaf = features.store.get_session(leaf_id).await.unwrap().unwrap();
  assert_eq!(leaf.task.as_ref().and_then(|spec| spec.improve_host.as_deref()), Some(KEYED_HOST));
}

#[tokio::test]
async fn a_turn_of_the_bound_session_carries_no_improve_host() {
  let (_home, tasks) = feature_context_with_login_hosts(&[KEYED_HOST]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  keyed_host_answers_ok(&features);
  let node = keyed_manager(&features, "synthetic-keyed-turn-node").await.unwrap();
  let _task = keyed_prompt_task(&features, "synthetic-keyed-turn", &node.id, KEYED_HOST);

  tick(&tasks).await;

  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the fire queues the session's turn input");
  let session = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(
    session.task.as_ref().and_then(|spec| spec.improve_host.as_deref()),
    None,
    "the bound session's turns run on this host; only the round worker carries the key"
  );
}

/// A `steps` task of the bound session `node_id` whose one step names the current `synthetic` option.
fn steps_task(features: &FeatureContext, name: &str, node_id: &str) -> ScheduledTaskConfig {
  let home = features.config.get().unwrap().charliebot_home.clone();
  let step_prompt = home.join(format!("{name}-step.md"));
  std::fs::write(&step_prompt, "Synthetic step\n\n## Expected Outputs\n- (none)\n").unwrap();
  write_task(
    &home,
    name,
    &json!({
      "cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node_id,
      "steps": [{"name": "work", "prompt_file": step_prompt.display().to_string(), "backend": "synthetic"}],
    }),
  );
  crate::loader::read_snapshot(features, &features.config.get().unwrap())
    .unwrap()
    .tasks
    .into_iter()
    .find(|task| task.name == name)
    .expect("the steps task loads")
}

/// A due fire of a steps task whose step prompt declares no outputs is refused: the bound session is told the task and
/// the step, and no step starts.
#[tokio::test]
async fn a_due_steps_fire_whose_step_declares_no_outputs_is_refused_and_starts_no_step() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-undeclared-node").await.unwrap();
  let step_prompt = home.path().join("undeclared-step.md");
  std::fs::write(&step_prompt, "Select candidates.\n").unwrap();
  write_task(
    home.path(),
    "undeclared-steps",
    &json!({
      "cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node.id,
      "steps": [{"name": "select", "prompt_file": step_prompt.display().to_string()}],
    }),
  );

  tick(&tasks).await;

  let expected = "scheduled task 'undeclared-steps' did not run: step 'select': task spec requires ## Expected Outputs";
  let errors = events_of(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert!(errors.iter().any(|error| text_of(error, "content").contains(expected)), "{errors:?}");
  assert!(
    features.store.child_ids(&node.id).unwrap().is_empty(),
    "the refused fire started no step"
  );
}

#[tokio::test]
async fn a_stale_session_backend_fails_prompt_master_steps_fires_and_bound_rounds_and_runs_handler_fires()
 {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-stale-node").await.unwrap();
  features.store.switch_backend(&node.id, "gone-id").await.unwrap();
  let prompt = prompt_task(&features, "synthetic-stale-prompt", &node.id, Some("/synthetic/repo"));
  let master = written_prompt_task(
    &features,
    "synthetic-stale-master",
    &json!({"cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node.id, "mode": "master"}),
  );
  let steps = steps_task(&features, "synthetic-stale-steps", &node.id);
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_task(
    &home,
    "synthetic-stale-handler",
    &json!({"cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node.id, "handler": "synthetic_handler"}),
  );

  tick(&tasks).await;

  let errors = events_of(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert_eq!(
    errors.len(),
    3,
    "one error per prompt, master and steps fire, none for the handler: {errors:?}"
  );
  assert!(errors.iter().all(|error| text_of(error, "content").contains("'gone-id'")), "{errors:?}");
  assert!(pending_inputs(&tasks, &node.id).is_empty(), "no input is queued");
  assert!(features.store.child_ids(&node.id).unwrap().is_empty(), "no worker starts");
  let session = features.store.get_session(&node.id).await.unwrap().unwrap();
  for name in [&prompt.name, &master.name, &steps.name] {
    let slot = &session.extra[TASK_SCHEDULE_SLOTS][name];
    assert_eq!(slot[LAST_RUN_STATUS], "failed", "{name}");
    assert!(slot[LAST_SCHEDULED_RUN].is_string(), "the failed fire advances the slot: {slot}");
  }
  let handler_slot = &session.extra[TASK_SCHEDULE_SLOTS]["synthetic-stale-handler"];
  assert!(handler_slot[LAST_SCHEDULED_RUN].is_string(), "the handler fires: {handler_slot}");
  assert_ne!(
    handler_slot[LAST_RUN_STATUS], "failed",
    "a handler fire runs whatever the backend names"
  );

  let (status, body) = bound_delegate(&tasks, &node.id, &prompt.name, "").await;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  assert!(body.to_string().contains("'gone-id'"), "{body}");
  assert_eq!(
    features.store.child_ids(&node.id).unwrap().len(),
    0,
    "the refused delegation builds no worker"
  );

  features.store.switch_backend(&node.id, "pool").await.unwrap();
  tick_minutes_after_start(&tasks, 4).await;
  let inputs = pending_inputs(&tasks, &node.id);
  assert!(
    inputs.iter().any(|input| text_of(input, "id").starts_with(&format!("cron:{}:", prompt.name))),
    "a pool id takes the prompt fire: {inputs:?}"
  );

  features.store.switch_backend(&node.id, "synthetic").await.unwrap();
  let current =
    prompt_task(&features, "synthetic-stale-current", &node.id, Some("/synthetic/repo"));
  tick_minutes_after_start(&tasks, 6).await;
  let inputs = pending_inputs(&tasks, &node.id);
  assert!(
    inputs.iter().any(|input| text_of(input, "id").starts_with(&format!("cron:{}:", current.name))),
    "a current option takes the prompt fire: {inputs:?}"
  );
}

#[tokio::test]
async fn a_keyed_round_refuses_a_member_kind_the_launcher_refuses() {
  let (_home, tasks) = feature_context_with_login_hosts(&[KEYED_HOST]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  keyed_host_answers_ok(&features);
  let node = keyed_manager(&features, "synthetic-keyed-kind-node").await.unwrap();
  let _task = keyed_prompt_task(&features, "synthetic-keyed-kind", &node.id, KEYED_HOST);

  tick(&tasks).await;
  assert_eq!(
    pending_inputs(&tasks, &node.id).len(),
    1,
    "a session on a member kind takes the fire"
  );

  features.store.switch_backend(&node.id, NON_KEYED_BACKEND_ID).await.unwrap();
  tick_minutes_after_start(&tasks, 4).await;
  let errors = events_of(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert_eq!(errors.len(), 1, "{errors:?}");
  assert!(text_of(&errors[0], "content").contains("(type 'gemini')"), "{errors:?}");
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the refused fire queues no input");
  assert!(features.store.child_ids(&node.id).unwrap().is_empty(), "no worker starts");
  let session = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(
    session.backend, NON_KEYED_BACKEND_ID,
    "the refusal leaves the session's backend unchanged"
  );
  assert_eq!(session.extra[TASK_SCHEDULE_SLOTS]["synthetic-keyed-kind"][LAST_RUN_STATUS], "failed");

  assert!(
    charliebot_services::improve_members::parse_member_kinds("  \n\n").is_err(),
    "an empty kind list is an error"
  );
}

/// A keyed round's member-kind rule refuses only a backend or `improve_review` target with no accepted member: a pool
/// that also holds an accepted member admits the round.
#[test]
fn keyed_member_kind_rules_admit_a_pool_with_an_accepted_member() {
  use charliebot_core::config::{CallClass, CallTarget, ConfigSchema, load_config};

  let home = tempfile::tempdir().unwrap();
  std::fs::write(
    home.path().join("config.yaml"),
    concat!(
      "backends:\n",
      "  options:\n",
      "    - {id: claude, label: C, type: cc-claude, billing: payg, model: m}\n",
      "    - {id: gem, label: G, type: gemini, billing: payg, model: m}\n",
      "    - {id: swe, label: S, type: devin, billing: payg, model: m}\n",
      "  pools:\n",
      "    - {id: mixed, label: M, members: [claude, gem]}\n",
      "    - {id: bare, label: B, members: [gem, swe]}\n",
      "  calls:\n",
      "    improve_review: mixed\n",
    ),
  )
  .unwrap();
  let schema =
    ConfigSchema { sections: Vec::new(), backend_types: vec!["cc-claude", "gemini", "devin"] };
  let mut cfg = load_config(home.path(), &schema).unwrap();

  for backend in ["claude", "mixed"] {
    assert_eq!(
      crate::rounds::session_backend_refusal(&cfg, backend, true).unwrap(),
      None,
      "{backend}: a pool with an accepted member admits the round"
    );
  }
  let refusal = crate::rounds::session_backend_refusal(&cfg, "bare", true)
    .unwrap()
    .expect("a pool with no accepted member refuses");
  assert!(refusal.contains("(type 'gemini')") && refusal.contains("(type 'devin')"), "{refusal}");

  cfg.backends.calls =
    [(CallClass::ImproveReview, CallTarget::Backend("bare".to_string()))].into_iter().collect();
  let refusal = crate::rounds::session_backend_refusal(&cfg, "claude", true)
    .unwrap()
    .expect("an improve_review target with no accepted member refuses");
  assert!(refusal.contains("(type 'gemini')") && refusal.contains("(type 'devin')"), "{refusal}");
}

/// A round's review runs on the `improve_review` call's backend on the improve host, so a member of that call with no
/// launcher kind refuses a round that the task's own backend would take.
#[test]
fn an_improve_review_member_without_a_launcher_kind_refuses_an_improve_host_round() {
  use charliebot_core::config::{ConfigSchema, load_config};

  let home = tempfile::tempdir().unwrap();
  std::fs::write(
    home.path().join("config.yaml"),
    concat!(
      "backends:\n",
      "  options:\n",
      "    - {id: claude, label: C, type: cc-claude, billing: payg, model: m}\n",
      "    - {id: gem, label: G, type: gemini, billing: payg, model: m}\n",
      "  calls:\n",
      "    improve_review: gem\n",
    ),
  )
  .unwrap();
  let schema = ConfigSchema { sections: Vec::new(), backend_types: vec!["cc-claude", "gemini"] };
  let cfg = load_config(home.path(), &schema).unwrap();

  assert_eq!(
    crate::rounds::session_backend_refusal(&cfg, "claude", false).unwrap(),
    None,
    "an unkeyed task is not checked"
  );
  for backend in ["claude", "gem"] {
    let refusal =
      crate::rounds::session_backend_refusal(&cfg, backend, true).unwrap().expect("refused");
    assert!(refusal.contains("backend 'gem' (type 'gemini')"), "{backend}: {refusal}");
  }
}

/// A keyed round bound to a pool that also holds members the launcher cannot run is admitted, and the round runs on
/// the member whose type has an accepted kind.
#[tokio::test]
async fn a_keyed_round_on_a_pool_with_an_unsupported_member_runs_on_the_supported_one() {
  let (_home, tasks) = feature_context_with_login_hosts(&[KEYED_HOST]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  keyed_host_answers_ok(&features);
  let node = keyed_manager(&features, "synthetic-keyed-mixed-node").await.unwrap();
  features.store.switch_backend(&node.id, "pool").await.unwrap();
  let task = keyed_prompt_task(&features, "synthetic-keyed-mixed", &node.id, KEYED_HOST);

  tick(&tasks).await;
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the mixed pool admits the fire");
  assert!(
    events_of(&features, &node.id, event_types::ASSISTANT_ERROR).is_empty(),
    "no refusal is posted"
  );

  let (_leaf, run) = bound_round_leaf(&tasks, &task, "").await;
  assert_eq!(
    run.backend.as_deref(),
    Some(KEYED_BACKEND_ID),
    "the round runs on the accepted member"
  );
}

/// A keyed round whose session backend pool holds no member the launcher accepts is refused before launch, naming
/// the unsupported members.
#[tokio::test]
async fn a_keyed_round_on_a_pool_with_no_supported_member_is_refused() {
  let (_home, tasks) = feature_context_with_auto_login_hosts(&["supa", "supb"], &[KEYED_HOST]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  keyed_host_answers_ok(&features);
  let node = auto_session(&features, "synthetic-keyed-bare-node").await.unwrap();
  let _task = keyed_prompt_task(&features, "synthetic-keyed-bare", &node.id, KEYED_HOST);

  tick(&tasks).await;

  let errors = events_of(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert_eq!(errors.len(), 1, "{errors:?}");
  let text = text_of(&errors[0], "content");
  assert!(text.contains("supa") && text.contains("supb"), "{text}");
  assert!(text.contains("no member kind"), "{text}");
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 0, "the refused fire queues no input");
  assert!(features.store.child_ids(&node.id).unwrap().is_empty(), "no worker starts");
}
