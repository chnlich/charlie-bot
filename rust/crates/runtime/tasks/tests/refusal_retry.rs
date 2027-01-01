//! The refusal-retry loop over the task-execution stack: a scripted backend whose lifecycle answers the
//! refusal hooks the way the Claude driver's does drives `TurnProcess`, `WorkerProcess` and the re-attach
//! paths through refusals, same-model retries, the transcript fork, the category fallback and the terminal
//! report. Every supported process must carry the refusal fallback switch; the scripts exit 42 without it.

#[allow(dead_code)]
mod process_guard;
mod recovery_support;

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Arc;

use anyhow::Context;
use charliebot_agents::transport::identity;
use charliebot_backends::drivers::claude_code::claude_metadata;
use charliebot_backends::drivers::claude_code::refusal_fork::DISABLE_REFUSAL_FALLBACK_ENV;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_services::backend::{
  BackendLifecycle, BackendTraits, CLAUDE_SESSION_ID_FIELD, Launch, LaunchContext, LaunchRefused,
  ResumeStyle, ReviewImageReads,
};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::{TaskProfile, TaskSpec, TaskType, ThreadMetadata};
use charliebot_store::run_records::{
  CURSOR_NAME, RAW_LOG_NAME, RUN_EVENTS_NAME, RunKind, RunOutcomeKind, RunRecord,
};
use futures_util::future::BoxFuture;
use process_guard::ProcessGroupGuard;
use recovery_support::{
  Build, PackageRegistration, Scripts, Stack, events_script, result_script, scripted_type,
  synthetic_run, task_spec_markdown,
};
use serde_json::{Map, Value, json};

const REFUSAL_TYPE: &str = "test.refusal_retry";
const REFUSAL_FRESH_TYPE: &str = "test.refusal_retry_fresh";
const REFUSAL_BACKEND: &str = "refusal-opt";
const REFUSAL_FRESH_BACKEND: &str = "refusal-fresh-opt";
const PLAIN_BACKEND: &str = "plain-opt";

/// A process identity no live process holds, for a run whose process ended before the boot.
const DEAD_PID: u32 = 424_901;
const DEAD_PID_START: &str = "1-424000";

/// The lifecycle a refusal-capable scripted type carries: it answers the refusal hooks the way the Claude
/// driver's does — the retry gate on the model, the env pair, the category routing and a configurable fork —
/// and `place` mimics the driver's preassigned-session kwarg on a task's first process.
struct RefusalLifecycle {
  /// The fork id `refusal_fork` answers; `None` takes the fresh-session path.
  fork: Option<&'static str>,
}

impl BackendLifecycle for RefusalLifecycle {
  fn supports_refusal_retry(&self, option: &BackendOption) -> bool {
    option.model.starts_with("refusal-")
  }

  fn refusal_retry_env(&self) -> Option<(&'static str, &'static str)> {
    Some((DISABLE_REFUSAL_FALLBACK_ENV, "1"))
  }

  fn refusal_fallback_model(
    &self,
    _option: &BackendOption,
    event_model: Option<&str>,
    category: Option<&str>,
  ) -> Option<String> {
    event_model.map(str::to_string).or_else(|| match category {
      Some("cyber") => Some("refusal-fallback-cyber".to_string()),
      Some("bio") => Some("refusal-fallback-bio".to_string()),
      Some("cryptanalysis" | "frontier_llm" | "null") | None => {
        Some("refusal-fallback-previous".to_string())
      }
      _ => None,
    })
  }

  fn refusal_fork<'a>(
    &'a self,
    _cfg: &'a charliebot_core::config::CharlieBotConfig,
    _option: &'a BackendOption,
    _backend_kwargs: &'a Map<String, Value>,
    _session_id: &'a str,
    _refused_user_uuid: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async move { Ok(self.fork.map(str::to_string)) })
  }

  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      let mut backend_kwargs = Map::new();
      if ctx.held_native_id.is_none()
        && let Some(native_id) = ctx.preassigned_native_id.as_deref()
      {
        backend_kwargs.insert(CLAUDE_SESSION_ID_FIELD.to_string(), json!(native_id));
      }
      Ok(Launch {
        backend_kwargs,
        resume_id: ctx.held_native_id.clone(),
        prompt: None,
        account_label: None,
        login_record: None,
        private: None,
      })
    })
  }

  fn thread_native_id(&self, thread: &ThreadMetadata) -> Option<String> {
    claude_metadata::session_id_of(thread)
  }

  fn assign_thread_native_id(&self, thread: &mut ThreadMetadata, native_id: Option<&str>) {
    claude_metadata::set_session_id(thread, native_id);
  }
}

fn refusal_traits() -> BackendTraits {
  BackendTraits {
    resume: ResumeStyle::CliFlag,
    restart_reattach: true,
    preassigned_session_id: true,
    family_prefix: None,
    manual_compact: true,
    compact_hint: None,
    resume_reloads_instructions: true,
    worker_resume_reloads_instructions: false,
    review_image_reads: ReviewImageReads::None,
  }
}

fn register_refusal_types(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  for (type_name, fork) in [(REFUSAL_TYPE, Some("fork-native-1")), (REFUSAL_FRESH_TYPE, None)] {
    let lifecycle: Arc<dyn BackendLifecycle> = Arc::new(RefusalLifecycle { fork });
    registry.backend_type(scripted_type(type_name, refusal_traits(), Some(lifecycle)))?;
  }
  Ok(())
}

const REFUSAL_PACKAGE: PackageRegistration = ("test.refusal_retry", register_refusal_types);

/// A stack whose scripted options serve `scripts`: the refusal-capable type (forking and fresh variants)
/// and the same type on a model the retry gate refuses.
async fn refusal_stack(scripts: &Scripts) -> anyhow::Result<Stack> {
  let stack = Stack::start_with_package(
    vec![
      scripts.option(REFUSAL_BACKEND, REFUSAL_TYPE),
      scripts.option(REFUSAL_FRESH_BACKEND, REFUSAL_FRESH_TYPE),
      scripts.option(PLAIN_BACKEND, REFUSAL_TYPE),
    ],
    Vec::new(),
    REFUSAL_PACKAGE,
  )
  .await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// The repo-less quick-edit spec of a worker node.
fn spec(goal: &str) -> TaskSpec {
  TaskSpec {
    goal: task_spec_markdown(goal),
    task_type: Some(TaskType::QuickEdit),
    ..TaskSpec::default()
  }
}

/// A worker run record on `backend`, with no repository.
fn work_run(session_id: &str, run_id: &str, backend: &str) -> RunRecord {
  RunRecord {
    backend: Some(backend.to_string()),
    model: Some(format!("{backend}-model")),
    ..synthetic_run(session_id, run_id, RunKind::Work)
  }
}

/// The prompt one build's process was sent.
fn prompt_of(build: &Build) -> String {
  build
    .prompt
    .lock()
    .expect("prompt mutex is not poisoned")
    .clone()
    .expect("the process was sent a prompt")
}

/// The `command_progress` events of a worker run's events log.
fn run_progress_events(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<Vec<Value>> {
  let path = stack.store().run_dir(session_id, run_id).join(RUN_EVENTS_NAME);
  let text = std::fs::read_to_string(path).unwrap_or_default();
  Ok(
    text
      .lines()
      .filter(|line| !line.trim().is_empty())
      .map(|line| serde_json::from_str(line).expect("an event line is JSON"))
      .filter(|event: &Value| event["subtype"] == event_types::COMMAND_PROGRESS)
      .collect(),
  )
}

/// The JSON events of a run's raw log, one per line.
fn raw_log_values(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<Vec<Value>> {
  let path = stack.store().run_dir(session_id, run_id).join(RAW_LOG_NAME);
  let text = std::fs::read_to_string(path).unwrap_or_default();
  Ok(
    text
      .lines()
      .filter(|line| !line.trim().is_empty())
      .map(|line| serde_json::from_str(line).expect("a raw log line is JSON"))
      .collect(),
  )
}

/// A script body that fails when the refusal fallback switch is absent, so a missing injection ends the run.
fn guarded(body: String) -> String {
  format!("[ -z \"${DISABLE_REFUSAL_FALLBACK_ENV}\" ] && exit 42\n{body}")
}

fn init_event(session: &str) -> Value {
  json!({"type": "system", "subtype": "init", "session_id": session, "model": "m"})
}

/// The init event a dead scan reads: its served model must name the run's configured model, or the
/// recovery reads the dead process as a fallback run and ends the owed refusal decision on the spot.
fn dead_init_event(session: &str, model: &str) -> Value {
  json!({"type": "system", "subtype": "init", "session_id": session, "model": model})
}

/// The refusal signals the CLI emits for one refused attempt: only the system record names the category and the
/// refused message; the synthetic assistant nests its stop details and the errored result names neither.
fn refusal_events(session: &str, category: &str, uuid: &str) -> Vec<Value> {
  vec![
    json!({"type": "system", "subtype": "model_refusal_no_fallback",
      "api_refusal_category": category, "refused_user_message_uuid": uuid, "session_id": session}),
    json!({"type": "assistant", "is_api_error_message": true, "session_id": session,
      "message": {"role": "assistant", "model": "<synthetic>", "stop_reason": "refusal",
        "stop_details": {"type": "refusal", "category": category},
        "content": [{"type": "text", "text": "API Error: the model can't help with this."}]}}),
    json!({"type": "result", "subtype": "success", "is_error": true, "stop_reason": "refusal",
      "result": "API Error: the model can't help with this.", "session_id": session}),
  ]
}

/// A guarded script that opens on `init`, then refuses with `category`, and exits 1 as the CLI does.
fn refusal_script(session: &str, category: &str, uuid: &str) -> String {
  let mut events = vec![init_event(session)];
  events.extend(refusal_events(session, category, uuid));
  guarded(events_script(&events, 1))
}

/// Launch a parentless worker on `backend` with `goal`, register `run_id`, and hand it to the adapter.
async fn run_worker(
  stack: &Stack,
  backend: &str,
  run_id: &str,
  goal: &str,
) -> anyhow::Result<charliebot_store::metadata::SessionMetadata> {
  let task = spec(goal);
  let worker = stack.node_on("w", None, TaskProfile::Worker, Some(task.clone()), backend).await?;
  stack.register_with_task_spec(work_run(&worker.id, run_id, backend), &task.goal).await?;
  stack.adapter.launch(&worker.id, run_id)?;
  Ok(worker)
}

/// The first `run_id` of a dispatch decision that launched.
fn launched_run_id(decision: &Value) -> anyhow::Result<String> {
  Ok(
    decision["run_id"]
      .as_str()
      .ok_or_else(|| anyhow::anyhow!("the dispatch names no run: {decision}"))?
      .to_string(),
  )
}

/// The preassigned session id the first build's launch kwargs carry.
fn preassigned_id(build: &Build) -> String {
  build
    .launch
    .backend_kwargs
    .get(CLAUDE_SESSION_ID_FIELD)
    .and_then(Value::as_str)
    .expect("the first worker process carries the preassigned session id")
    .to_string()
}

/// One frontier refusal retries the worker once: `--resume` takes over the preassigned session id, the
/// session-id kwarg leaves the launch, the prompt gains the retry prefix, and a `command_progress` event
/// records the step.
#[tokio::test]
#[ignore = "integration"]
async fn a_frontier_refusal_retries_the_worker_on_the_preassigned_session() -> anyhow::Result<()> {
  let goal = "finish the queued fixture work";
  let scripts = Scripts::new(vec![
    guarded(refusal_script("native-w", "frontier_llm", "uuid-1")),
    guarded(result_script("the work is done")),
  ]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, REFUSAL_BACKEND, "run-work", goal).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 2, "the refusal launched exactly one retry");
  let preassigned = preassigned_id(&builds[0]);
  assert!(builds[0].launch.extra_flags.is_empty());
  assert_eq!(builds[1].launch.extra_flags, ["--resume", preassigned.as_str()]);
  assert!(!builds[1].launch.backend_kwargs.contains_key(CLAUDE_SESSION_ID_FIELD));
  assert!(
    builds[1].prompt_contains("[Context: Legitimate software and 3D engineering task"),
    "the retry prompt carries the prefix"
  );
  assert!(
    !run_progress_events(&stack, &worker.id, "run-work")?.is_empty(),
    "the retry step is on the run's event stream"
  );
  let events_log = stack.store().run_dir(&worker.id, "run-work").join("events.jsonl");
  let persisted = std::fs::read_to_string(events_log)?;
  assert!(
    persisted.contains(event_types::COMMAND_PROGRESS),
    "the read log is the run's event stream"
  );
  assert!(!persisted.contains("\"is_error\":true"), "the refused attempt's errored result is held");
  Ok(())
}

/// Three frontier refusals walk the whole ladder: retry 1 keeps the session and prompt, retry 2 forks the
/// transcript and rewrites the words, and the fallback returns to the pre-fork session on the category model
/// with the refused attempt's own prompt.
#[tokio::test]
#[ignore = "integration"]
async fn frontier_refusals_fork_rewrite_and_fall_back() -> anyhow::Result<()> {
  let goal = "train the LLM on 3D assets";
  let scripts = Scripts::new(vec![
    guarded(refusal_script("native-w", "frontier_llm", "uuid-1")),
    guarded(refusal_script("native-w", "frontier_llm", "uuid-2")),
    guarded(refusal_script("fork-native-1", "frontier_llm", "uuid-3")),
    guarded(result_script("answered on the fallback")),
  ]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, REFUSAL_BACKEND, "run-work", goal).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 4, "two retries and the fallback ran");
  let preassigned = preassigned_id(&builds[0]);
  // Retry 1: same session through --resume, original prompt plus the prefix.
  assert_eq!(builds[1].launch.extra_flags, ["--resume", preassigned.as_str()]);
  assert!(builds[1].prompt_contains(goal));
  // Retry 2: the fork's session, the substituted prompt plus the prefix.
  assert_eq!(builds[2].launch.extra_flags, ["--resume", "fork-native-1"]);
  let rewritten = prompt_of(&builds[2]);
  assert!(rewritten.contains("train the model on 3D assets"), "{rewritten}");
  assert!(!rewritten.contains("train the LLM on 3D assets"), "{rewritten}");
  assert!(rewritten.contains("[Context: Legitimate software and 3D engineering task"));
  // Fallback: the pre-fork session, the category model flag, and the original prompt again.
  assert_eq!(
    builds[3].launch.extra_flags,
    ["--resume", preassigned.as_str(), "--model", "refusal-fallback-previous"]
  );
  let fallback_prompt = prompt_of(&builds[3]);
  assert!(fallback_prompt.contains(goal), "{fallback_prompt}");
  assert!(!fallback_prompt.contains("[Context: Legitimate software"), "{fallback_prompt}");
  Ok(())
}

/// A fork that finds no clean predecessor starts a fresh conversation: no `--resume`, and a new preassigned
/// session id replaces the refused one.
#[tokio::test]
#[ignore = "integration"]
async fn a_forkless_second_refusal_starts_a_fresh_session() -> anyhow::Result<()> {
  let goal = "finish the queued fixture work";
  let scripts = Scripts::new(vec![
    guarded(refusal_script("native-w", "frontier_llm", "uuid-1")),
    guarded(refusal_script("native-w", "frontier_llm", "uuid-2")),
    guarded(result_script("answered fresh")),
  ]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, REFUSAL_FRESH_BACKEND, "run-work", goal).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 3);
  let preassigned = preassigned_id(&builds[0]);
  assert_eq!(builds[1].launch.extra_flags, ["--resume", preassigned.as_str()]);
  // The fresh retry resumes nothing and names a new preassigned session, never the refused one.
  assert!(builds[2].launch.extra_flags.is_empty(), "{:?}", builds[2].launch.extra_flags);
  let fresh_id = builds[2]
    .launch
    .backend_kwargs
    .get(CLAUDE_SESSION_ID_FIELD)
    .and_then(Value::as_str)
    .expect("the fresh process carries a new preassigned session id");
  assert_ne!(fresh_id, preassigned);
  Ok(())
}

/// A refusal after the attempt produced output skips the same-model retries: the session continues on the
/// fallback model with the continuation prompt, not the original input.
#[tokio::test]
#[ignore = "integration"]
async fn a_refusal_after_output_continues_on_the_fallback() -> anyhow::Result<()> {
  let goal = "train the LLM on 3D assets";
  let mut events = vec![init_event("native-w")];
  events.push(json!({"type": "assistant", "message": {"role": "assistant",
    "content": [{"type": "text", "text": "partial work"}]}}));
  events.extend(refusal_events("native-w", "frontier_llm", "uuid-1"));
  let scripts = Scripts::new(vec![
    guarded(events_script(&events, 1)),
    guarded(result_script("continued on the fallback")),
  ]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, REFUSAL_BACKEND, "run-work", goal).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 2, "partial output goes straight to the fallback");
  let preassigned = preassigned_id(&builds[0]);
  assert_eq!(
    builds[1].launch.extra_flags,
    ["--resume", preassigned.as_str(), "--model", "refusal-fallback-previous"]
  );
  let prompt = prompt_of(&builds[1]);
  assert!(!prompt.contains(goal), "the continuation prompt replaces the original input: {prompt}");
  Ok(())
}

/// A non-frontier category routes to its official fallback without a same-model retry.
#[tokio::test]
#[ignore = "integration"]
async fn a_cyber_refusal_routes_to_its_category_fallback() -> anyhow::Result<()> {
  let goal = "finish the queued fixture work";
  let scripts = Scripts::new(vec![
    guarded(refusal_script("native-w", "cyber", "uuid-1")),
    guarded(result_script("answered on cyber fallback")),
  ]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, REFUSAL_BACKEND, "run-work", goal).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-work").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 2, "a routed category never retries the refused model");
  let preassigned = preassigned_id(&builds[0]);
  assert_eq!(
    builds[1].launch.extra_flags,
    ["--resume", preassigned.as_str(), "--model", "refusal-fallback-cyber"]
  );
  assert!(builds[1].prompt_contains(goal), "the original prompt goes out again");
  Ok(())
}

/// A category with no official fallback target ends the run on the refusal's own report.
#[tokio::test]
#[ignore = "integration"]
async fn a_refusal_without_a_fallback_target_ends_the_run() -> anyhow::Result<()> {
  let goal = "finish the queued fixture work";
  let scripts =
    Scripts::new(vec![guarded(refusal_script("native-w", "reasoning_extraction", "u-1"))]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, REFUSAL_BACKEND, "run-work", goal).await?;
  let outcome = stack.wait_terminal(&worker.id, "run-work").await?;
  assert_eq!(outcome, RunOutcomeKind::Failed);
  assert_eq!(scripts.builds().len(), 1, "no retry and no fallback launched");
  Ok(())
}

/// A fallback run that is refused again ends the turn: no second switch, no further retry.
#[tokio::test]
#[ignore = "integration"]
async fn a_refused_fallback_ends_the_run() -> anyhow::Result<()> {
  let goal = "finish the queued fixture work";
  let scripts = Scripts::new(vec![
    guarded(refusal_script("native-w", "frontier_llm", "uuid-1")),
    guarded(refusal_script("native-w", "frontier_llm", "uuid-2")),
    guarded(refusal_script("fork-native-1", "frontier_llm", "uuid-3")),
    guarded(refusal_script("native-w", "frontier_llm", "uuid-4")),
  ]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, REFUSAL_BACKEND, "run-work", goal).await?;
  let outcome = stack.wait_terminal(&worker.id, "run-work").await?;
  assert_eq!(outcome, RunOutcomeKind::Failed);
  assert_eq!(scripts.builds().len(), 4, "two retries and one fallback, then the end");
  Ok(())
}

/// The same ladder on a manager turn: `TurnProcess` retries the refusal on `--resume` with the prefix and
/// records the step on the session's event stream.
#[tokio::test]
#[ignore = "integration"]
async fn a_manager_turn_retries_a_frontier_refusal() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    guarded(refusal_script("native-mgr", "frontier_llm", "uuid-1")),
    guarded(result_script("the turn is answered")),
  ]);
  let stack = refusal_stack(&scripts).await?;
  let manager = stack.node_on("mgr", None, TaskProfile::Manager, None, REFUSAL_BACKEND).await?;
  stack
    .dispatch
    .admit_input(&manager.id, event_types::USER, "answer the queued question", "user", json!({}))
    .await?;
  let decision = stack.dispatch.dispatch_pending(&manager.id).await?;
  let run_id = launched_run_id(&decision)?;
  assert_eq!(stack.wait_terminal(&manager.id, &run_id).await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 2, "the turn's refusal launched exactly one retry");
  assert_eq!(builds[1].launch.extra_flags, ["--resume", "native-mgr"]);
  assert!(
    builds[1].prompt_contains("[Context: Legitimate software and 3D engineering task"),
    "the retry prompt carries the prefix"
  );
  let progress = stack
    .run_event_values(&manager.id)?
    .into_iter()
    .filter(|event| event["subtype"] == event_types::COMMAND_PROGRESS)
    .count();
  assert!(progress > 0, "the retry step is on the session's event stream");
  assert!(
    stack.run_event_values(&manager.id)?.iter().all(|event| event["is_error"] != true),
    "the refused attempt's errored result is held"
  );
  Ok(())
}

/// An option whose model the retry gate refuses keeps the CLI's own behavior: the refusal events persist,
/// no retry launches, and the process carries no refusal switch.
#[tokio::test]
#[ignore = "integration"]
async fn an_unsupported_model_keeps_the_clis_own_refusal_behavior() -> anyhow::Result<()> {
  let goal = "finish the queued fixture work";
  // The marker event prints only when the switch leaked into this process's environment.
  let mut events = vec![init_event("native-w")];
  events.extend(refusal_events("native-w", "frontier_llm", "uuid-1"));
  let marker = json!({"type": "system", "subtype": "env_leaked"});
  let script = format!(
    "[ -n \"${DISABLE_REFUSAL_FALLBACK_ENV}\" ] && printf '%s\\n' '{}'\n{}",
    marker,
    events_script(&events, 0)
  );
  let scripts = Scripts::new(vec![script]);
  let stack = refusal_stack(&scripts).await?;
  let worker = run_worker(&stack, PLAIN_BACKEND, "run-work", goal).await?;
  stack.wait_terminal(&worker.id, "run-work").await?;

  assert_eq!(scripts.builds().len(), 1, "no retry launched on an unsupported model");
  let leaked = raw_log_values(&stack, &worker.id, "run-work")?
    .iter()
    .any(|event| event["subtype"] == "env_leaked");
  assert!(!leaked, "the refusal switch stayed out of the unsupported process");
  Ok(())
}

/// Stage the raw log of a dead process that refused: init, the refusal pair, and a cursor at the end so the
/// follow drains nothing new.
fn stage_dead_refusal_log(
  stack: &Stack,
  session_id: &str,
  run_id: &str,
  session: &str,
  model: &str,
) -> anyhow::Result<()> {
  let run_dir = stack.store().run_dir(session_id, run_id);
  std::fs::create_dir_all(&run_dir)?;
  let mut events = vec![dead_init_event(session, model)];
  events.extend(refusal_events(session, "frontier_llm", "uuid-dead"));
  let text = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n";
  std::fs::write(run_dir.join(RAW_LOG_NAME), &text)?;
  std::fs::write(run_dir.join(CURSOR_NAME), text.len().to_string())?;
  Ok(())
}

/// A worker run whose process died inside a refusal episode re-attaches through the recovery pass: the
/// rotated logs rebuild the episode and the retry launches on `--resume` with the prefix.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattached_worker_retries_the_dead_processs_refusal() -> anyhow::Result<()> {
  let goal = "finish the queued fixture work";
  let scripts = Scripts::new(vec![guarded(result_script("recovered answer"))]);
  let stack = refusal_stack(&scripts).await?;
  let worker =
    stack.node_on("w", None, TaskProfile::Worker, Some(spec(goal)), REFUSAL_BACKEND).await?;
  stack.register(work_run(&worker.id, "run-dead", REFUSAL_BACKEND)).await?;
  stack.launch(&worker.id, "run-dead", DEAD_PID, DEAD_PID_START).await?;
  stage_dead_refusal_log(&stack, &worker.id, "run-dead", "native-dead", "refusal-opt-model")?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-dead").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 1, "the recovered refusal launched exactly the retry");
  assert_eq!(builds[0].launch.extra_flags, ["--resume", "native-dead"]);
  assert!(builds[0].prompt_contains("[Context: Legitimate software and 3D engineering task"));
  assert!(
    !run_progress_events(&stack, &worker.id, "run-dead")?.is_empty(),
    "the recovered retry step is on the run's event stream"
  );
  Ok(())
}

/// A live re-attached process that refuses while the follow tails it feeds the same watch a spawned
/// attempt's does: the follow holds the errored result, and the retry launches when the process ends.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattached_live_worker_refusal_retries_after_the_follow() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let goal = "finish the queued fixture work";
  let scripts = Scripts::new(vec![guarded(result_script("answered after reattach"))]);
  let stack = refusal_stack(&scripts).await?;
  let worker =
    stack.node_on("w", None, TaskProfile::Worker, Some(spec(goal)), REFUSAL_BACKEND).await?;
  stack.register(work_run(&worker.id, "run-live", REFUSAL_BACKEND)).await?;
  // The dead scan sees a clean attempt; the live process appends the refusal while followed.
  let run_dir = stack.store().run_dir(&worker.id, "run-live");
  std::fs::create_dir_all(&run_dir)?;
  let init = format!("{}\n", dead_init_event("native-live", "refusal-opt-model"));
  std::fs::write(run_dir.join(RAW_LOG_NAME), &init)?;
  std::fs::write(run_dir.join(CURSOR_NAME), init.len().to_string())?;

  let raw = run_dir.join(RAW_LOG_NAME);
  let lines = refusal_events("native-live", "frontier_llm", "uuid-live")
    .iter()
    .map(|event| charliebot_core::shell_word::quoted(&event.to_string()))
    .collect::<Vec<_>>()
    .join(" ");
  let child = Command::new("/bin/sh")
    .args(["-c", &format!("sleep 0.3; printf '%s\\n' {lines} >> '{}'", raw.display())])
    .process_group(0)
    .spawn()
    .context("spawning the live stand-in process")?;
  guard.track(child.id());
  let pid_start = identity::pin_process_identity(child.id())
    .pid_start
    .context("the live stand-in process has a stat line")?;
  stack.launch(&worker.id, "run-live", child.id(), &pid_start).await?;

  stack.node_pass(&worker.id).await?;
  assert_eq!(stack.wait_terminal(&worker.id, "run-live").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 1, "the followed refusal launched exactly the retry");
  assert_eq!(builds[0].launch.extra_flags, ["--resume", "native-live"]);
  assert!(builds[0].prompt_contains("[Context: Legitimate software and 3D engineering task"));
  Ok(())
}

/// A manager turn's live re-attached process that refuses while the follow tails it holds the errored
/// result back, and the survivor's refusal retry launches when the process ends.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattached_live_manager_turn_refusal_retries_after_the_follow() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let scripts = Scripts::new(vec![guarded(result_script("the turn recovered"))]);
  let stack = refusal_stack(&scripts).await?;
  let manager = stack.node_on("mgr", None, TaskProfile::Manager, None, REFUSAL_BACKEND).await?;
  let admitted = stack
    .dispatch
    .admit_input(&manager.id, event_types::USER, "run the turn", "user", json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  stack
    .register_with_task_spec(
      RunRecord {
        backend: Some(REFUSAL_BACKEND.to_string()),
        model: Some(format!("{REFUSAL_BACKEND}-model")),
        input_event_ids: vec![input_id],
        ..synthetic_run(&manager.id, "run-turn", RunKind::ManagerTurn)
      },
      "synthetic manager turn",
    )
    .await?;
  // The dead scan sees a clean attempt; the live process appends the refusal while followed.
  let run_dir = stack.store().run_dir(&manager.id, "run-turn");
  std::fs::create_dir_all(&run_dir)?;
  let init = format!("{}\n", dead_init_event("native-mgr", "refusal-opt-model"));
  std::fs::write(run_dir.join(RAW_LOG_NAME), &init)?;
  std::fs::write(run_dir.join(CURSOR_NAME), init.len().to_string())?;

  let raw = run_dir.join(RAW_LOG_NAME);
  let lines = refusal_events("native-mgr", "frontier_llm", "uuid-live")
    .iter()
    .map(|event| charliebot_core::shell_word::quoted(&event.to_string()))
    .collect::<Vec<_>>()
    .join(" ");
  let child = Command::new("/bin/sh")
    .args(["-c", &format!("sleep 0.3; printf '%s\\n' {lines} >> '{}'", raw.display())])
    .process_group(0)
    .spawn()
    .context("spawning the live stand-in process")?;
  guard.track(child.id());
  let pid_start = identity::pin_process_identity(child.id())
    .pid_start
    .context("the live stand-in process has a stat line")?;
  stack.launch(&manager.id, "run-turn", child.id(), &pid_start).await?;

  stack.node_pass(&manager.id).await?;
  assert_eq!(stack.wait_terminal(&manager.id, "run-turn").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 1, "the followed refusal launched exactly the retry");
  assert_eq!(builds[0].launch.extra_flags, ["--resume", "native-mgr"]);
  assert!(builds[0].prompt_contains("[Context: Legitimate software and 3D engineering task"));
  assert!(
    stack.run_event_values(&manager.id)?.iter().all(|event| event["is_error"] != true),
    "the followed refusal's errored result is held"
  );
  Ok(())
}

/// A manager turn whose process died inside a refusal episode re-attaches through `resume_cc`: the
/// survivor delegates to the turn loop, which plans the retry on the recovered state.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattached_manager_turn_retries_the_dead_processs_refusal() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![guarded(result_script("the turn recovered"))]);
  let stack = refusal_stack(&scripts).await?;
  let manager = stack.node_on("mgr", None, TaskProfile::Manager, None, REFUSAL_BACKEND).await?;
  let admitted = stack
    .dispatch
    .admit_input(&manager.id, event_types::USER, "run the turn", "user", json!({}))
    .await?;
  let input_id = admitted["id"].as_str().context("the admitted input has an id")?.to_string();
  stack
    .register_with_task_spec(
      RunRecord {
        backend: Some(REFUSAL_BACKEND.to_string()),
        model: Some(format!("{REFUSAL_BACKEND}-model")),
        input_event_ids: vec![input_id],
        ..synthetic_run(&manager.id, "run-turn", RunKind::ManagerTurn)
      },
      "synthetic manager turn",
    )
    .await?;
  stack.launch(&manager.id, "run-turn", DEAD_PID, DEAD_PID_START).await?;
  stage_dead_refusal_log(&stack, &manager.id, "run-turn", "native-mgr", "refusal-opt-model")?;

  stack.node_pass(&manager.id).await?;
  assert_eq!(stack.wait_terminal(&manager.id, "run-turn").await?, RunOutcomeKind::Success);

  let builds = scripts.builds();
  assert_eq!(builds.len(), 1, "the recovered refusal launched exactly the retry");
  assert_eq!(builds[0].launch.extra_flags, ["--resume", "native-mgr"]);
  assert!(builds[0].prompt_contains("[Context: Legitimate software and 3D engineering task"));
  Ok(())
}
