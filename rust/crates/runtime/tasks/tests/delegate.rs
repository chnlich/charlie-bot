//! The delegation route's gate, backend choice, and child record, plus the
//! session-message relay that the same router serves. Each case drives `routes::routes` through `post_delegate` (or
//! `post_delegate_as` for a run token, `post_internal_with_key` for the relay) on a synthetic task tree.
//!
//! The adapter starts a delegated run's process at once, so the cases that must hold it open use `HANG` and let
//! the guard kill it, or run it to a terminal fact.

#[allow(dead_code)]
mod process_guard;
mod recovery_support;

use std::path::Path;

use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_store::control_events;
use charliebot_store::metadata::{
  ColdReadSpec, PARENT_SESSION_ID, SessionMetadata, TaskApprover, TaskProfile, TaskSpec, TaskType,
};
use charliebot_store::run_records::{self, RunKind, RunOutcomeKind, RunRecord};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::existing_pr_landing::EXISTING_PR_ROUTE;
use charliebot_tasks::routes;
use process_guard::ProcessGroupGuard;
use recovery_support::{
  BACKEND_ID, BACKEND_TYPE, ROTATION_POOL_ID, Scripts, Stack, cold_read_body,
  init_repo_with_origin, post_delegate, post_delegate_as, post_internal_with_key, result_script,
  settle_until, synthetic_git, task_spec_markdown, write_sitrep,
};
use serde_json::{Map, Value, json};

/// The script a launched process runs until the guard kills it.
const HANG: &str = "sleep 30";

/// The backend options the pool cases route between: the first is the session's and the first pool member.
const OPTIONS: [&str; 3] = ["opus", "codex-o3", "kimi-k2.5"];

/// A stack whose backend options are `ids`, each serving `scripts` in launch order, with the operator's access key on
/// disk and a rotate pool named `pool` whose members are `pool`.
async fn stack_with(scripts: &Scripts, ids: &[&str], pool: &[&str]) -> anyhow::Result<Stack> {
  let options = ids.iter().map(|id| scripts.option(id, BACKEND_TYPE)).collect();
  let stack = Stack::start_with(options, pool.iter().map(|id| id.to_string()).collect()).await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// A task node on `backend`, created under the operator's caller.
async fn node(
  stack: &Stack,
  request_id: &str,
  parent: Option<&str>,
  profile: TaskProfile,
  backend: &str,
) -> anyhow::Result<SessionMetadata> {
  let task = TaskSpec {
    goal: format!("synthetic {request_id}"),
    repo_path: None,
    base_branch: None,
    task_type: None,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  Ok(
    stack
      .store()
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent.map(str::to_string),
          profile,
          task: Some(task),
          name: Some(format!("Synthetic {request_id}")),
          backend: Some(backend.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await?,
  )
}

/// The operator's user message on `session_id`: the real user input a delegation chain needs.
async fn user_message(stack: &Stack, session_id: &str, content: &str) -> anyhow::Result<()> {
  stack.dispatch.admit_input(session_id, event_types::USER, content, "user", json!({})).await?;
  Ok(())
}

/// The delegation body one test sends (`conftest.delegate_payload`): a repository task on `repo` against `main`.
fn delegate_body(session_id: &str, repo: &Path, task_type: &str) -> Value {
  json!({
    "session_id": session_id,
    "description": task_spec_markdown("## Goal\n\nfix the thing"),
    "task_type": task_type,
    "keep_worktree": false,
    "repo_path": repo.display().to_string(),
    "base_branch": "main",
  })
}

/// The repo-less verify delegation body.
fn verify_body(session_id: &str) -> Value {
  json!({
    "session_id": session_id,
    "description": task_spec_markdown("## Goal\n\ncheck the thing"),
    "task_type": "verify",
    "keep_worktree": false,
    "repo_path": null,
    "base_branch": null,
  })
}

/// A delegation body that names `backend`.
fn with_backend(mut body: Value, backend: &str) -> Value {
  body["backend"] = json!(backend);
  body
}

/// Point the stack's `backends.routing` at a script that consumes the request and answers `answer` verbatim.
fn install_router(stack: &Stack, answer: &str) -> anyhow::Result<()> {
  let path = stack.cfg.charliebot_home.join("synthetic-router.sh");
  std::fs::write(&path, format!("set -eu\ncat >/dev/null\nprintf '%s' '{answer}'\n"))?;
  let mut cfg = (*stack.cfg).clone();
  cfg.backends.routing = Some(charliebot_core::config::RoutingConfig {
    command: vec!["/bin/sh".to_string(), path.display().to_string()],
  });
  stack.replace_config(cfg)
}

/// A string field of a response body.
fn text(body: &Value, key: &str) -> anyhow::Result<String> {
  Ok(
    body[key]
      .as_str()
      .ok_or_else(|| anyhow::anyhow!("the body names no {key}: {body}"))?
      .to_string(),
  )
}

/// The stored session `session_id`.
async fn session_of(stack: &Stack, session_id: &str) -> anyhow::Result<SessionMetadata> {
  Ok(stack.store().get_session(session_id).await?.expect("the session exists"))
}

/// The stored run `run_id` of `session_id`.
fn run_of(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<RunRecord> {
  Ok(stack.store().read_run_sync(session_id, run_id)?.expect("the run is recorded"))
}

/// Wait until the run's process exists, and track it so the guard kills it when the test ends.
async fn track_launch(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<()> {
  settle_until(|| {
    Ok(stack.store().read_run_sync(session_id, run_id)?.is_some_and(|run| run.pid.is_some()))
  })
  .await?;
  let pid = run_of(stack, session_id, run_id)?.pid.expect("the launch records its pid");
  guard.track(pid);
  Ok(())
}

/// A launched run and the child it runs under name `backend`; the launched process is tracked.
async fn assert_launched_on(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  response: &Value,
  backend: &str,
) -> anyhow::Result<()> {
  assert_first_run(stack, guard, response, backend, backend).await
}

/// A launched run routed through the pool: the child keeps the pool id and the first run launched on `member`, and the
/// parent's delegation event for that run names the pool.
async fn assert_launched_in_pool(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  response: &Value,
  member: &str,
) -> anyhow::Result<()> {
  assert_first_run(stack, guard, response, ROTATION_POOL_ID, member).await?;
  let (parent, run_id) = (text(response, PARENT_SESSION_ID)?, text(response, "run_id")?);
  let delegated = stack
    .run_events(&parent)?
    .into_iter()
    .find(|event| {
      event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(event_types::TASK_DELEGATED)
        && event.get("thread_id").and_then(charliebot_store::compact::CompactValue::as_str)
          == Some(run_id.as_str())
    })
    .expect("the parent holds the delegation event of the launched run");
  assert_eq!(
    delegated.get(event_types::POOL).and_then(charliebot_store::compact::CompactValue::as_str),
    Some(ROTATION_POOL_ID),
    "the delegation event names the pool"
  );
  Ok(())
}

/// The launched process is tracked; the child record names `child_backend` and the first run `run_backend`.
async fn assert_first_run(
  stack: &Stack,
  guard: &ProcessGroupGuard,
  response: &Value,
  child_backend: &str,
  run_backend: &str,
) -> anyhow::Result<()> {
  let (session_id, run_id) = (text(response, "session_id")?, text(response, "run_id")?);
  track_launch(stack, guard, &session_id, &run_id).await?;
  assert_eq!(session_of(stack, &session_id).await?.backend, child_backend, "the child record");
  assert_eq!(
    run_of(stack, &session_id, &run_id)?.backend.as_deref(),
    Some(run_backend),
    "the first run"
  );
  Ok(())
}

/// The run a verify delegation launched, once it settles.
async fn settled_verify_run(stack: &Stack, response: &Value) -> anyhow::Result<RunRecord> {
  let (session_id, run_id) = (text(response, "session_id")?, text(response, "run_id")?);
  stack.wait_terminal(&session_id, &run_id).await?;
  run_of(stack, &session_id, &run_id)
}

/// Wait until every run of `session_id` has a terminal fact.
async fn settle_runs(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  settle_until(|| {
    let events = stack.run_events(session_id)?;
    for run in stack.run_records(session_id)? {
      if run_records::terminal_outcome(&events, &run.id)?.is_none() {
        return Ok(false);
      }
    }
    Ok(true)
  })
  .await
}

/// An `Authorization` header carrying a run token for `run_id`, signed with the synthetic access key.
fn run_token_header(session_id: &str, run_id: &str, agent: &str) -> anyhow::Result<String> {
  let claims = RunTokenClaims {
    session_id: session_id.to_string(),
    run_id: run_id.to_string(),
    agent: agent.to_string(),
  };
  Ok(format!("Bearer {}", run_token::sign_run_token(&claims, "synthetic-access-key")?))
}

/// A child manager with no user message of its own delegates through an authorized ancestor. One leaf and one run are
/// created, and a replay returns the same child and run without a second process.
#[tokio::test]
#[ignore = "integration"]
async fn authorized_ancestor_delegates_without_a_local_user_message() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![result_script("leaf done")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &root.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);
  let payload = delegate_body(&child.id, &repo, "quick-edit");

  let (status, first) = post_delegate(&router, payload.clone()).await?;
  assert_eq!(status, StatusCode::OK, "{first}");
  let (leaf, run_id) = (text(&first, "session_id")?, text(&first, "run_id")?);
  assert_eq!(first["parent_session_id"], child.id.as_str());
  let leaf_meta = session_of(&stack, &leaf).await?;
  assert_eq!(leaf_meta.profile, TaskProfile::Worker);
  assert_eq!(leaf_meta.task_parent_id.as_deref(), Some(child.id.as_str()));
  let runs: Vec<String> = stack.run_records(&leaf)?.into_iter().map(|run| run.id).collect();
  assert_eq!(runs, vec![run_id.clone()]);

  // The replayed request returns the original product, never a sibling.
  let (replay_status, replay) = post_delegate(&router, payload).await?;
  assert_eq!(replay_status, StatusCode::OK, "{replay}");
  assert_eq!(replay["session_id"], leaf.as_str());
  assert_eq!(replay["run_id"], run_id.as_str());

  stack.wait_terminal(&leaf, &run_id).await?;
  assert_eq!(
    stack.store().child_ids(&child.id)?,
    vec![leaf],
    "one leaf for the operation and its replay"
  );
  assert_eq!(scripts.builds().len(), 1, "one process for the operation and its replay");
  Ok(())
}

/// A question is a real user message, so the root and the child each delegate an implement worker under their own
/// question.
#[tokio::test]
#[ignore = "integration"]
async fn user_questions_admit_root_and_child_delegations() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new((0..4).map(|n| result_script(&format!("done {n}"))).collect());
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &root.id, "Can you fix the flaky test?").await?;
  user_message(&stack, &child.id, "Which file holds it?").await?;
  let router = routes::routes(&stack.tasks);

  for caller in [&root.id, &child.id] {
    let (status, body) = post_delegate(&router, delegate_body(caller, &repo, "implement")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let leaf = session_of(&stack, &text(&body, "session_id")?).await?;
    assert_eq!(leaf.profile, TaskProfile::Worker);
    assert_eq!(leaf.task_parent_id.as_deref(), Some(caller.as_str()));
    settle_runs(&stack, &leaf.id).await?;
  }
  Ok(())
}

/// A root manager with no user message (shaped like a cron-bound session) delegates a worker child.
#[tokio::test]
#[ignore = "integration"]
async fn root_manager_without_user_message_delegates_worker() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![result_script("leaf done")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  stack.queue_run(&root.id, "root-run", RunKind::ManagerTurn).await?;
  stack.launch(&root.id, "root-run", 424_242, "ps-root").await?;
  stack
    .store()
    .append_chat_event(
      &root.id,
      json!({
        "type": event_types::SCHEDULED_TRIGGER,
        "actor": "system",
        "source_session_id": root.id,
        "content": "scheduled tick",
      }),
    )
    .await?;
  let auth = run_token_header(&root.id, "root-run", "manager-agent")?;
  let guard = ProcessGroupGuard::new();
  let (status, body) = post_delegate_as(
    &routes::routes(&stack.tasks),
    delegate_body(&root.id, &repo, "quick-edit"),
    &auth,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let (leaf, run_id) = (text(&body, "session_id")?, text(&body, "run_id")?);
  track_launch(&stack, &guard, &leaf, &run_id).await?;
  assert_eq!(session_of(&stack, &leaf).await?.profile, TaskProfile::Worker);
  stack.wait_terminal(&leaf, &run_id).await?;
  Ok(())
}

/// The child holds its own user message, but the archived root closes the line. The route refuses and nothing is
/// created.
#[tokio::test]
#[ignore = "integration"]
async fn closed_ancestor_refuses_delegation() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &child.id, "Can you fix it?").await?;
  // The root's archive close fact, which closes the task the gate reads (`archived_close_event`).
  let guard = stack.store().control_lock().await;
  let close = control_events::archived_close_event(
    &root.id,
    "close-root",
    "archived by the user",
    None,
    None,
    None,
    control_events::ACTOR_USER,
    &[],
    &[],
  );
  stack.store().append_control_fact(&guard, &root.id, close).await?;
  drop(guard);

  let (status, body) =
    post_delegate(&routes::routes(&stack.tasks), delegate_body(&child.id, &repo, "quick-edit"))
      .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert!(
    text(&body, "detail")?.contains(&root.id),
    "the refusal names the closed ancestor: {body}"
  );
  assert!(scripts.builds().is_empty());
  assert!(stack.store().child_ids(&child.id)?.is_empty());
  Ok(())
}

/// Agents run only under a manager, so a worker cannot delegate.
#[tokio::test]
#[ignore = "integration"]
async fn worker_caller_cannot_delegate() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  let worker = node(&stack, "w", Some(&child.id), TaskProfile::Worker, BACKEND_ID).await?;
  user_message(&stack, &root.id, "Take off. Ship the feature.").await?;

  let (status, body) =
    post_delegate(&routes::routes(&stack.tasks), delegate_body(&worker.id, &repo, "quick-edit"))
      .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert!(text(&body, "detail")?.contains(&worker.id), "the refusal names the worker: {body}");
  assert!(scripts.builds().is_empty());
  Ok(())
}

/// A run token bound to one node cannot create a worker under a different node.
#[tokio::test]
#[ignore = "integration"]
async fn foreign_run_token_cannot_delegate() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &root.id, "Take off. Ship the feature.").await?;
  let agents_child =
    node(&stack, "agent-leaf", Some(&child.id), TaskProfile::Worker, BACKEND_ID).await?;
  stack.queue_run(&agents_child.id, "agent-run", RunKind::Work).await?;
  stack.launch(&agents_child.id, "agent-run", 424_242, "ps-agent-run").await?;
  let auth = run_token_header(&agents_child.id, "agent-run", "worker")?;

  let (status, body) = post_delegate_as(
    &routes::routes(&stack.tasks),
    delegate_body(&child.id, &repo, "quick-edit"),
    &auth,
  )
  .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert_eq!(
    stack.store().child_ids(&child.id)?,
    vec![agents_child.id.clone()],
    "no worker was created"
  );
  assert!(scripts.builds().is_empty());
  Ok(())
}

/// An open manager without a user message launches both verify and repo tasks, and closing the root blocks both.
#[tokio::test]
#[ignore = "integration"]
async fn open_manager_launches_verify_and_repo_without_user_message_and_closed_root_blocks_both()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![
    result_script("verdict: no\nRESULT: 1 mismatch (0 approval)"),
    result_script("leaf done"),
  ]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);

  let (status, verify) = post_delegate(&router, verify_body(&child.id)).await?;
  assert_eq!(status, StatusCode::OK, "{verify}");
  let run = settled_verify_run(&stack, &verify).await?;
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&run.session_id)?, &run.id)?,
    Some(RunOutcomeKind::Success)
  );

  let (status, leaf) =
    post_delegate(&router, delegate_body(&child.id, &repo, "quick-edit")).await?;
  assert_eq!(status, StatusCode::OK, "{leaf}");
  let leaf_id = text(&leaf, "session_id")?;
  settle_runs(&stack, &leaf_id).await?;
  assert_eq!(scripts.builds().len(), 2);

  let guard = stack.store().control_lock().await;
  let close = control_events::build_control_event(
    "task_closed",
    control_events::ACTOR_SYSTEM,
    &root.id,
    None,
    None,
    [("outcome".to_string(), json!("completed"))],
  );
  stack.store().append_control_fact(&guard, &root.id, close).await?;
  drop(guard);

  let (blocked_verify, _) = post_delegate(&router, verify_body(&child.id)).await?;
  assert_eq!(blocked_verify, StatusCode::FORBIDDEN);
  let (blocked_repo, _) =
    post_delegate(&router, delegate_body(&child.id, &repo, "quick-edit")).await?;
  assert_eq!(blocked_repo, StatusCode::FORBIDDEN);
  assert_eq!(stack.store().child_ids(&child.id)?, vec![text(&verify, "session_id")?, leaf_id]);
  Ok(())
}

/// An implement spec that asks its work run to land an existing pull request is refused at dispatch with the merge route
/// named, and no child is created. The same spec as a quick-edit task passes that refusal, because a quick-edit run is
/// the route that merges the pull request.
#[tokio::test]
#[ignore = "integration"]
async fn implement_spec_that_lands_a_pull_request_is_refused_and_quick_edit_passes()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![result_script("merged")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);
  let goal = task_spec_markdown("## Goal\nLand PR #6338 (the reviewed perf.md change) on main.");

  let mut implement = delegate_body(&manager.id, &repo, "implement");
  implement["description"] = json!(goal);
  let (status, response) = post_delegate(&router, implement).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert!(text(&response, "detail")?.contains(EXISTING_PR_ROUTE), "{response}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());

  let mut quick = delegate_body(&manager.id, &repo, "quick-edit");
  quick["description"] = json!(goal);
  let (status, response) = post_delegate(&router, quick).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  settle_runs(&stack, &text(&response, "session_id")?).await?;
  Ok(())
}

/// With `github.direct_land_repos` present: an unlisted repository's implement spec is stored with `- branch` and
/// replays to the same child, `- land` is refused, and a listed repository's spec is stored as sent.
#[tokio::test]
#[ignore = "integration"]
async fn direct_landing_grant_decides_the_stored_delivery() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  // The configured URL names GitHub; the rewrite keeps every fetch on the synthetic origin.
  let github = "https://github.com/acme/widget.git";
  synthetic_git(&repo, &["config", "remote.origin.url", github])?;
  synthetic_git(&repo, &["config", &format!("url.{}.insteadOf", origin.display()), github])?;
  let scripts = Scripts::new(vec![result_script("done"); 2]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);
  let grant = |entries: &[&str]| {
    let mut cfg = (*stack.cfg).clone();
    cfg.github.direct_land_repos = Some(entries.iter().map(|entry| entry.to_string()).collect());
    stack.replace_config(cfg)
  };
  grant(&[])?;
  let body = delegate_body(&manager.id, &repo, "implement");
  let mut land = body.clone();
  land["description"] = json!(format!("{}\n## Delivery\n- land\n", text(&body, "description")?));
  let (status, response) = post_delegate(&router, land).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());

  let (status, first) = post_delegate(&router, body.clone()).await?;
  assert_eq!(status, StatusCode::OK, "{first}");
  let child = text(&first, "session_id")?;
  let stored = session_of(&stack, &child).await?.task.expect("the task is stored").goal;
  assert!(stored.ends_with("## Delivery\n- branch\n"), "{stored}");
  let (status, replay) = post_delegate(&router, body.clone()).await?;
  assert_eq!(status, StatusCode::OK, "{replay}");
  assert_eq!(text(&replay, "session_id")?, child);
  settle_runs(&stack, &child).await?;

  grant(&["Acme/Widget"])?;
  let mut listed = body.clone();
  listed["description"] =
    json!(text(&body, "description")?.replace("fix the thing", "fix the listed thing"));
  let (status, response) = post_delegate(&router, listed.clone()).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let other = text(&response, "session_id")?;
  let stored = session_of(&stack, &other).await?.task.expect("the task is stored").goal;
  assert_eq!(stored, text(&listed, "description")?);
  settle_runs(&stack, &other).await?;
  Ok(())
}

/// A retired base branch is refused in each of its spellings and creates no child; its replacement is admitted, and so
/// is the same name in a repository that `github.retired_branches` does not list.
#[tokio::test]
#[ignore = "integration"]
async fn a_retired_base_branch_is_refused_at_dispatch() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  // The configured URL names GitHub; the rewrite keeps every fetch on the synthetic origin.
  let github = "https://github.com/acme/widget.git";
  synthetic_git(&repo, &["config", "remote.origin.url", github])?;
  synthetic_git(&repo, &["config", &format!("url.{}.insteadOf", origin.display()), github])?;
  synthetic_git(&repo, &["push", "-q", "origin", "main:refs/heads/old/main"])?;
  synthetic_git(&repo, &["push", "-q", "origin", "main:refs/heads/new/main"])?;
  let scripts = Scripts::new(vec![result_script("done"); 2]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);
  let retire = |repository: &str| {
    let mut cfg = (*stack.cfg).clone();
    let branches = [("old/main".to_string(), "new/main".to_string())].into();
    cfg.github.retired_branches = [(repository.to_string(), branches)].into();
    stack.replace_config(cfg)
  };
  let body = |base: &str| {
    let mut body = delegate_body(&manager.id, &repo, "quick-edit");
    body["description"] = json!(task_spec_markdown(&format!("## Goal\n\nwork on {base}")));
    body["base_branch"] = json!(base);
    body
  };

  retire("Acme/Widget")?;
  for base in ["old/main", "origin/old/main", "refs/heads/old/main"] {
    let (status, response) = post_delegate(&router, body(base)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert!(text(&response, "detail")?.contains("new/main"), "{response}");
  }
  assert!(stack.store().child_ids(&manager.id)?.is_empty());

  let (status, response) = post_delegate(&router, body("new/main")).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  settle_runs(&stack, &text(&response, "session_id")?).await?;
  retire("acme/other")?;
  let (status, response) = post_delegate(&router, body("old/main")).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  settle_runs(&stack, &text(&response, "session_id")?).await?;
  Ok(())
}

/// A base that the launch would refuse is refused with the launch's text and creates no child. Every base that the
/// launch accepts is admitted, and so is one that origin does not answer for.
#[tokio::test]
#[ignore = "integration"]
async fn a_base_branch_the_launch_would_refuse_is_refused_at_dispatch() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  let task_branch = "charliebot/task-1796000000-abcdef12";
  synthetic_git(&repo, &["push", "-q", "origin", &format!("main:refs/heads/{task_branch}")])?;
  // Local `ahead` holds a commit that origin lacks, and local `behind` lacks one that origin holds.
  synthetic_git(&repo, &["push", "-q", "origin", "main:refs/heads/ahead"])?;
  synthetic_git(&repo, &["branch", "behind", "main"])?;
  synthetic_git(&repo, &["switch", "-q", "-c", "ahead"])?;
  synthetic_git(&repo, &["commit", "-q", "--allow-empty", "-m", "local only"])?;
  synthetic_git(&repo, &["push", "-q", "origin", "ahead:refs/heads/behind"])?;
  let tip = synthetic_git(&repo, &["rev-parse", "origin/ahead"])?;
  synthetic_git(&repo, &["branch", "unpublished", "main"])?;
  let scripts = Scripts::new(vec![result_script("done"); 5]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);
  let body = |base: &str| {
    let mut body = delegate_body(&manager.id, &repo, "implement");
    body["description"] = json!(task_spec_markdown(&format!("## Goal\n\nwork on {base}")));
    body["base_branch"] = json!(base);
    body
  };

  let unknown = format!("the landing base of task branch {task_branch} is unknown");
  let refused = [
    ("ahead", "pass origin/ahead"),
    (task_branch, unknown.as_str()),
    ("unpublished", "Publish unpublished to origin"),
  ];
  for (base, reason) in refused {
    let (status, response) = post_delegate(&router, body(base)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert!(text(&response, "detail")?.contains(reason), "{response}");
  }
  assert!(stack.store().child_ids(&manager.id)?.is_empty());

  for base in ["behind", "origin/ahead", tip.as_str(), "origin/main"] {
    let mut accepted = body(base);
    // A commit is no landing target, so that dispatch is one that never lands.
    if base == tip {
      accepted["task_type"] = json!("quick-edit");
    }
    let (status, response) = post_delegate(&router, accepted).await?;
    assert_eq!(status, StatusCode::OK, "{base}: {response}");
    settle_runs(&stack, &text(&response, "session_id")?).await?;
  }

  std::fs::rename(&origin, dir.path().join("gone.git"))?;
  let (status, response) = post_delegate(&router, body("ahead")).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  settle_runs(&stack, &text(&response, "session_id")?).await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn implement_spec_naming_a_web_path_is_refused_until_it_names_its_demo() -> anyhow::Result<()>
{
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![result_script("done")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);
  let spec = |demo: &str| {
    task_spec_markdown(&format!(
      "## Goal\nKeep the Status click through a redraw.\n\n## Required Behavior\n\
       - Change `web/static/js/chat/status-panel.js`.\n{demo}\n## Acceptance Tests\n- The Status suite passes."
    ))
  };

  let mut implement = delegate_body(&manager.id, &repo, "implement");
  implement["description"] = json!(spec(""));
  let (status, response) = post_delegate(&router, implement.clone()).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert!(text(&response, "detail")?.contains("has no Demo line"), "{response}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());

  implement["description"] = json!(spec("Demo: status-panel.png\n"));
  let (status, response) = post_delegate(&router, implement).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  settle_runs(&stack, &text(&response, "session_id")?).await?;
  Ok(())
}

/// The CLI's run token delegates a read-only verify with no user instruction anywhere, and the repo-less child runs to
/// a result.
#[tokio::test]
#[ignore = "integration"]
async fn agent_run_token_delegates_verify_without_a_takeoff() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verdict: yes")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  stack.queue_run(&child.id, "child-run", RunKind::ManagerTurn).await?;
  stack.launch(&child.id, "child-run", 424_242, "ps-child-run").await?;
  let auth = run_token_header(&child.id, "child-run", "manager-agent")?;

  let (status, verify) =
    post_delegate_as(&routes::routes(&stack.tasks), verify_body(&child.id), &auth).await?;
  assert_eq!(status, StatusCode::OK, "{verify}");
  let leaf = session_of(&stack, &text(&verify, "session_id")?).await?;
  assert_eq!(leaf.profile, TaskProfile::Worker);
  assert_eq!(leaf.task_parent_id.as_deref(), Some(child.id.as_str()));
  let task = leaf.task.expect("the verify child carries its task");
  assert_eq!(task.task_type, Some(TaskType::Verify));
  assert!(task.repo_path.is_none());
  let run = settled_verify_run(&stack, &verify).await?;
  assert_eq!(
    run_records::terminal_outcome(&stack.run_events(&leaf.id)?, &run.id)?,
    Some(RunOutcomeKind::Success)
  );
  assert_eq!(scripts.builds().len(), 1);
  Ok(())
}

/// A closed manager delegates a repo task. The gate refuses, and no child or delegation fact is written.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_task_returns_403_when_manager_is_closed() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let guard = stack.store().control_lock().await;
  let close = control_events::build_control_event(
    "task_closed",
    control_events::ACTOR_SYSTEM,
    &manager.id,
    None,
    None,
    [("outcome".to_string(), json!("completed"))],
  );
  stack.store().append_control_fact(&guard, &manager.id, close).await?;
  drop(guard);

  let (status, body) =
    post_delegate(&routes::routes(&stack.tasks), delegate_body(&manager.id, &repo, "implement"))
      .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  let delegated = stack.run_events(&manager.id)?.iter().any(|event| {
    event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
      == Some(event_types::TASK_DELEGATED)
  });
  assert!(!delegated, "no delegation fact was written");
  assert!(scripts.builds().is_empty());
  Ok(())
}

/// A verify delegation names no repository, and the schema gate refuses one before the session is read.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_task_verify_rejects_repo_path() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let body = json!({
    "session_id": manager.id,
    "description": task_spec_markdown("check"),
    "task_type": "verify",
    "repo_path": repo.display().to_string(),
    "base_branch": null,
  });

  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert!(text(&response, "detail")?.contains("repo_path"), "{response}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  Ok(())
}

/// A force-push grant on a script-run task, which has no push step, is refused at dispatch and creates no worker.
#[tokio::test]
#[ignore = "integration"]
async fn a_force_push_grant_on_a_script_run_task_is_refused_at_dispatch() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let mut body = delegate_body(&manager.id, &repo, "script-run");
  body["force_push_branch"] = json!("sync/example-main");

  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert!(text(&response, "detail")?.contains("--force-push-branch"), "{response}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  Ok(())
}

/// A grant on the default branch of an unlisted repository is refused and stores nothing. A task branch and a topic
/// branch of it, the default branch of a listed one, and any branch with the field absent are accepted.
#[tokio::test]
#[ignore = "integration"]
async fn a_grant_on_the_default_branch_of_an_unlisted_repository_is_refused_at_dispatch()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  // The configured URL names GitHub; the rewrite keeps every fetch on the synthetic origin.
  let github = "https://github.com/acme/widget.git";
  synthetic_git(&repo, &["config", "remote.origin.url", github])?;
  synthetic_git(&repo, &["config", &format!("url.{}.insteadOf", origin.display()), github])?;
  let scripts = Scripts::new(vec![result_script("done"); 4]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);
  let serve = |listed: Option<&[&str]>| {
    let mut cfg = (*stack.cfg).clone();
    cfg.github.direct_land_repos =
      listed.map(|list| list.iter().map(|entry| entry.to_string()).collect());
    stack.replace_config(cfg)
  };
  let body = |branch: &str| {
    let mut body = delegate_body(&manager.id, &repo, "quick-edit");
    body["description"] = json!(task_spec_markdown(&format!("## Goal\n\nrewrite {branch}")));
    body["force_push_branch"] = json!(branch);
    body
  };

  serve(Some(&[]))?;
  let (status, response) = post_delegate(&router, body("main")).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  let detail = text(&response, "detail")?;
  assert!(
    detail.contains("acme/widget") && detail.contains("github.direct_land_repos"),
    "{detail}"
  );
  assert!(stack.store().child_ids(&manager.id)?.is_empty());

  let cases: [(Option<&[&str]>, &str); 4] = [
    (Some(&[]), "charliebot/task-1-synthetic"),
    (Some(&[]), "release/main"),
    (Some(&["acme/widget"]), "main"),
    (None, "main"),
  ];
  for (index, (listed, branch)) in cases.into_iter().enumerate() {
    serve(listed)?;
    let mut request = body(branch);
    request["description"] = json!(task_spec_markdown(&format!("## Goal\n\ncase {index}")));
    let (status, response) = post_delegate(&router, request).await?;
    assert_eq!(status, StatusCode::OK, "{branch} {listed:?}: {response}");
    settle_runs(&stack, &text(&response, "session_id")?).await?;
  }
  Ok(())
}

/// A declared branch that the task cannot publish is refused and creates no worker; the landing target, a granted
/// branch and a branch that origin holds are admitted.
#[tokio::test]
#[ignore = "integration"]
async fn an_expected_ref_the_worker_cannot_push_is_refused_at_dispatch() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  synthetic_git(&repo, &["push", "-q", "origin", "main:refs/heads/published"])?;
  let scripts = Scripts::new(vec![result_script("done"); 3]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);
  let body = |task_type: &str, branch: &str| {
    let mut body = delegate_body(&manager.id, &repo, task_type);
    body["description"] =
      json!(task_spec_markdown(&format!("## Goal\n\npublish {branch}")).replace(
        "## Expected Outputs\n- (none)",
        &format!("## Expected Outputs\n- ref:refs/heads/{branch}")
      ));
    body
  };

  for task_type in ["implement", "script-run"] {
    let (status, response) = post_delegate(&router, body(task_type, "absent")).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert!(text(&response, "detail")?.contains("ref:refs/heads/absent"), "{response}");
  }
  assert!(stack.store().child_ids(&manager.id)?.is_empty());

  let mut granted = body("quick-edit", "granted");
  granted["force_push_branch"] = json!("granted");
  for admitted in [granted, body("script-run", "published"), body("implement", "main")] {
    let (status, response) = post_delegate(&router, admitted).await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    settle_runs(&stack, &text(&response, "session_id")?).await?;
  }
  Ok(())
}

/// Each repo-scoped type takes `repo_path` and `base_branch` together, so one of them alone is refused. Covers the six
/// parametrized cases (three types, two halves).
#[tokio::test]
#[ignore = "integration"]
async fn repo_scoped_types_take_repo_and_base_together() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);

  for task_type in ["implement", "quick-edit", "script-run"] {
    for half in ["repo", "branch"] {
      let body = json!({
        "session_id": manager.id,
        "description": task_spec_markdown("do it"),
        "task_type": task_type,
        "repo_path": (half == "repo").then(|| repo.display().to_string()),
        "base_branch": (half == "branch").then_some("main"),
      });
      let (status, response) = post_delegate(&router, body).await?;
      assert_eq!(status, StatusCode::BAD_REQUEST, "{task_type} with only the {half}: {response}");
      assert!(
        text(&response, "detail")?.contains("together"),
        "{task_type} with only the {half}: {response}"
      );
    }
  }
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  Ok(())
}

/// Omitting `repo_path` and `base_branch` together is a valid repo-less delegation for each of the three types.
#[tokio::test]
#[ignore = "integration"]
async fn repo_less_request_passes_the_schema_gate() -> anyhow::Result<()> {
  let scripts = Scripts::new((0..3).map(|n| result_script(&format!("done {n}"))).collect());
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);

  for task_type in ["implement", "quick-edit", "script-run"] {
    let body = json!({
      "session_id": manager.id,
      "description": task_spec_markdown("do it and write the result to /synthetic/host/result.md"),
      "task_type": task_type,
      "repo_path": null,
      "base_branch": null,
    });
    let (status, response) = post_delegate(&router, body).await?;
    assert_eq!(status, StatusCode::OK, "{task_type}: {response}");
    let child = session_of(&stack, &text(&response, "session_id")?).await?;
    assert!(
      child.task.as_ref().is_some_and(|task| task.repo_path.is_none()),
      "{task_type} is repo-less"
    );
    stack.wait_terminal(&child.id, &text(&response, "run_id")?).await?;
  }
  Ok(())
}

/// A backend the configuration does not name is refused, and nothing is created.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_task_returns_400_for_invalid_backend() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;

  let body = with_backend(delegate_body(&manager.id, &repo, "implement"), "codex-o3");
  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert!(text(&response, "detail")?.contains("codex-o3"), "{response}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  Ok(())
}

/// A verify without a backend takes the first pool member that differs from the session's backend.
#[tokio::test]
#[ignore = "integration"]
async fn verify_no_backend_defaults_to_first_differing_preference() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verdict: yes")]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus", "codex-o3"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), verify_body(&manager.id)).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  assert_eq!(settled_verify_run(&stack, &response).await?.backend.as_deref(), Some("codex-o3"));
  Ok(())
}

/// A session backend outside the pool leaves the first pool member.
#[tokio::test]
#[ignore = "integration"]
async fn verify_no_backend_session_backend_not_in_preference_uses_first_entry() -> anyhow::Result<()>
{
  let scripts = Scripts::new(vec![result_script("verdict: yes")]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus", "codex-o3"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "kimi-k2.5").await?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), verify_body(&manager.id)).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  assert_eq!(settled_verify_run(&stack, &response).await?.backend.as_deref(), Some("opus"));
  Ok(())
}

/// With no pool, a verify keeps the session's backend.
#[tokio::test]
#[ignore = "integration"]
async fn verify_no_backend_empty_preference_keeps_session_backend() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verdict: yes")]);
  let stack = stack_with(&scripts, &OPTIONS, &[]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "codex-o3").await?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), verify_body(&manager.id)).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  assert_eq!(settled_verify_run(&stack, &response).await?.backend.as_deref(), Some("codex-o3"));
  Ok(())
}

/// A named backend wins over the pool's preference.
#[tokio::test]
#[ignore = "integration"]
async fn verify_explicit_backend_wins_over_preference() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verdict: yes")]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus", "codex-o3"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;

  let body = with_backend(verify_body(&manager.id), "kimi-k2.5");
  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  assert_eq!(settled_verify_run(&stack, &response).await?.backend.as_deref(), Some("kimi-k2.5"));
  Ok(())
}

/// A named backend the configuration does not hold is refused.
#[tokio::test]
#[ignore = "integration"]
async fn verify_unknown_explicit_backend_returns_400() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus", "codex-o3"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;

  let body = with_backend(verify_body(&manager.id), "nonexistent");
  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert_eq!(
    text(&response, "detail")?,
    "backend 'nonexistent' is not a backends.options or backends.pools id; valid ids: ['codex-o3', 'kimi-k2.5', \
     'opus', 'pool']"
  );
  assert!(scripts.builds().is_empty());
  Ok(())
}

/// The requested backend stays on the child record, its first work run, and the next work run the dispatcher
/// reserves.
/// The review half (a review on a pool member other than the work run's backend) is not covered: the review spawn
/// is private to the task execution adapter.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_child_and_its_later_runs_keep_the_requested_backend() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string(), HANG.to_string()]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;

  let body = with_backend(delegate_body(&manager.id, &repo, "implement"), "codex-o3");
  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let child = text(&response, "session_id")?;
  let first_id = text(&response, "run_id")?;
  assert_launched_on(&stack, &guard, &response, "codex-o3").await?;

  // The first work run settled; the parent's message reserves the next one.
  stack.record_terminal(&child, &first_id, RunOutcomeKind::Success).await?;
  let message = json!({"from_session": manager.id});
  stack
    .dispatch
    .admit_input(&child, event_types::AGENT_MESSAGE, "one more tweak", "agent", message)
    .await?;
  let decision = stack.dispatch.dispatch_pending(&child).await?;
  assert_eq!(decision["launch"], true);
  let follow_id = text(&decision, "run_id")?;
  track_launch(&stack, &guard, &child, &follow_id).await?;
  let follow = run_of(&stack, &child, &follow_id)?;
  assert_eq!(follow.kind, RunKind::Work);
  assert_eq!(follow.backend.as_deref(), Some("codex-o3"));
  Ok(())
}

/// A verify without a backend takes the cross-model member; the child record keeps the pool it was routed through.
#[tokio::test]
#[ignore = "integration"]
async fn verify_delegate_child_records_the_cross_model_backend() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("verdict: yes")]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus", "codex-o3"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), verify_body(&manager.id)).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let first = settled_verify_run(&stack, &response).await?;
  assert_eq!(first.backend.as_deref(), Some("codex-o3"), "the first run");
  assert_eq!(
    session_of(&stack, &text(&response, "session_id")?).await?.backend,
    ROTATION_POOL_ID,
    "the child record"
  );
  Ok(())
}

/// An implement without a backend takes the pool, which here holds the parent's backend. The child keeps the pool id,
/// and the first run records the member.
#[tokio::test]
#[ignore = "integration"]
async fn implement_delegate_without_backend_resolves_to_the_parent_backend() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string()]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), delegate_body(&manager.id, &repo, "implement"))
      .await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  assert_launched_in_pool(&stack, &guard, &response, "opus").await?;
  Ok(())
}

/// An implement that names no backend takes the first pool member, a named backend is never pooled, and a verify takes
/// the next member other than the session's own.
#[tokio::test]
#[ignore = "integration"]
async fn pool_runs_unnamed_workers_and_leaves_named_and_verify_routing() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string(), HANG.to_string(), HANG.to_string()]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus", "codex-o3", "kimi-k2.5"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);

  let (status, unnamed) =
    post_delegate(&router, delegate_body(&manager.id, &repo, "implement")).await?;
  assert_eq!(status, StatusCode::OK, "{unnamed}");
  assert_launched_in_pool(&stack, &guard, &unnamed, "opus").await?;

  let named = with_backend(delegate_body(&manager.id, &repo, "quick-edit"), "kimi-k2.5");
  let (status, named) = post_delegate(&router, named).await?;
  assert_eq!(status, StatusCode::OK, "{named}");
  assert_launched_on(&stack, &guard, &named, "kimi-k2.5").await?;

  let (status, verify) = post_delegate(&router, verify_body(&manager.id)).await?;
  assert_eq!(status, StatusCode::OK, "{verify}");
  assert_launched_in_pool(&stack, &guard, &verify, "codex-o3").await?;
  Ok(())
}

/// An unpinned implement asks the router when `backends.routing` is set, runs on the backend the router names, and keeps
/// the route and its reason on the child record. Without routing, the same delegation takes the pool.
#[tokio::test]
#[ignore = "integration"]
async fn an_unpinned_implement_takes_the_routers_answer() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string()]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus", "codex-o3"]).await?;
  install_router(&stack, r#"{"routed":true,"backends":["kimi-k2.5"],"reason":"context p=0.9"}"#)?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), delegate_body(&manager.id, &repo, "implement"))
      .await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  assert_launched_on(&stack, &guard, &response, "kimi-k2.5").await?;
  let child = session_of(&stack, &text(&response, "session_id")?).await?;
  assert_eq!(
    child.extra("route"),
    Some(&json!({"backends": ["kimi-k2.5"], "reason": "context p=0.9"})),
    "the child record keeps the route"
  );
  Ok(())
}

/// A manager with no user message delegates a cold read. The open manager chain admits it, the child is named after
/// the page file, and its first run goes to the first pool member.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_delegation_from_a_manager_succeeds_without_takeoff() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string()]);
  let stack = stack_with(&scripts, &["opus", "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = node(&stack, "root", None, TaskProfile::Manager, "opus").await?;

  let (status, response) =
    post_delegate(&routes::routes(&stack.tasks), cold_read_body(&manager.id, &page)).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let child = session_of(&stack, &text(&response, "session_id")?).await?;
  assert_eq!(child.task_parent_id.as_deref(), Some(manager.id.as_str()));
  assert_eq!(child.profile, TaskProfile::Worker);
  assert_eq!(child.name, format!("Cold read: {}", page.file_name().unwrap().to_string_lossy()));
  let task = child.task.clone().expect("the cold-read child carries its task");
  assert_eq!(task.task_type, Some(TaskType::ColdRead));
  assert_eq!(
    task.cold_read,
    Some(ColdReadSpec {
      page_path: page.display().to_string(),
      genre: "sitrep".to_string(),
      trigger: "where are we?".to_string(),
    })
  );
  assert!(task.repo_path.is_none() && task.base_branch.is_none());
  assert_launched_in_pool(&stack, &guard, &response, "alpha").await?;
  Ok(())
}

/// A cold-read delegation that names a repository or a base branch is refused with 400, and no child is written.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_delegation_with_a_repo_field_gets_400() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &["opus", "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = node(&stack, "root", None, TaskProfile::Manager, "opus").await?;
  let router = routes::routes(&stack.tasks);

  for (field, value) in [("repo_path", json!("/synthetic/repo")), ("base_branch", json!("main"))] {
    let mut body = cold_read_body(&manager.id, &page);
    body[field] = value;
    let (status, response) = post_delegate(&router, body).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert_eq!(response["detail"], format!("cold-read delegations are repo-less; omit {field}"));
  }
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  Ok(())
}

/// A cold-read delegation without its `cold_read` spec is refused with 400.
#[tokio::test]
#[ignore = "integration"]
async fn cold_read_delegation_requires_cold_read() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &["opus", "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = node(&stack, "root", None, TaskProfile::Manager, "opus").await?;
  let mut body = cold_read_body(&manager.id, &page);
  body["cold_read"] = Value::Null;

  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert_eq!(response["detail"], "cold-read delegations require cold_read");
  Ok(())
}

/// A verify delegation that carries a `cold_read` spec is refused with 400.
#[tokio::test]
#[ignore = "integration"]
async fn other_task_types_reject_cold_read() -> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let page = write_sitrep(dir.path())?;
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &["opus", "alpha", "beta"], &["alpha", "beta"]).await?;
  let manager = node(&stack, "root", None, TaskProfile::Manager, "opus").await?;
  let mut body = cold_read_body(&manager.id, &page);
  body["task_type"] = json!("verify");

  let (status, response) = post_delegate(&routes::routes(&stack.tasks), body).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert_eq!(response["detail"], "verify delegations reject cold_read");
  Ok(())
}

/// One relay from `from` to `to` carrying `content`, as `charliebot session send` posts it from `from`.
async fn relay(
  stack: &Stack,
  from: &str,
  to: &str,
  content: &str,
) -> anyhow::Result<(StatusCode, Value)> {
  relay_as(stack, Some(from), json!({"target_session_id": to, "content": content})).await
}

/// One session-message body posted under the access key, naming `caller` as the caller session when it is given.
async fn relay_as(
  stack: &Stack,
  caller: Option<&str>,
  body: Value,
) -> anyhow::Result<(StatusCode, Value)> {
  post_internal_with_key(
    &routes::routes(&stack.tasks),
    "/api/internal/session-message",
    body,
    caller,
  )
  .await
}

/// The `agent_message` events admitted into `session_id`, in order.
fn admitted_messages(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .run_events(session_id)?
      .iter()
      .map(|event| event.to_value())
      .filter(|event| event["type"] == event_types::AGENT_MESSAGE)
      .collect(),
  )
}

/// A relay to an archived task node is refused with 409 and the archived sentence, and the node stays archived.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_refuses_an_archived_task_node() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let caller = node(&stack, "caller", None, TaskProfile::Manager, BACKEND_ID).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager, BACKEND_ID).await?;
  stack
    .completion
    .archive_subtree(
      &target.id,
      Some("synthetic-delegate-archive"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await?;

  let (status, body) = relay(&stack, &caller.id, &target.id, "status please").await?;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  assert_eq!(
    body["detail"],
    format!(
      concat!(
        "task {} has ended and is archived; to continue its work, dispatch a new task ",
        "that carries the commits already on its task branch"
      ),
      target.id
    )
  );
  assert_eq!(stack.store().task_state(&target.id)?, "archived");
  Ok(())
}

/// A script that announces `native_id` as its conversation, then prints one result carrying `text`.
fn native_result_script(native_id: &str, text: &str) -> String {
  let init = json!({"type": "system", "subtype": "init", "session_id": native_id});
  format!("printf '%s\\n' '{init}'; {}", result_script(text))
}

/// The refusal of a relay to an archived session that the rule does not reopen: the sentence of an ended task.
fn ended_detail(session_id: &str) -> String {
  format!(
    concat!(
      "task {} has ended and is archived; to continue its work, dispatch a new task ",
      "that carries the commits already on its task branch"
    ),
    session_id
  )
}

/// Appends an archive close fact on `session_id` whose actor is `actor`, the record an archive by that actor writes.
async fn archive_with_actor(stack: &Stack, session_id: &str, actor: &str) -> anyhow::Result<()> {
  let close = control_events::archived_close_event(
    session_id,
    &format!("archive-by-{actor}"),
    "archived",
    None,
    None,
    None,
    actor,
    &[],
    &[],
  );
  append_close(stack, session_id, close).await
}

/// Appends an archive close fact on `session_id` whose record names no actor.
async fn archive_without_actor(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  let mut close = control_events::archived_close_event(
    session_id,
    "archive-without-actor",
    "archived",
    None,
    None,
    None,
    control_events::ACTOR_USER,
    &[],
    &[],
  );
  let fields =
    close.as_object_mut().ok_or_else(|| anyhow::anyhow!("a close fact is a JSON object"))?;
  fields.remove(control_events::ACTOR_FIELD);
  append_close(stack, session_id, close).await
}

async fn append_close(stack: &Stack, session_id: &str, close: Value) -> anyhow::Result<()> {
  let guard = stack.store().control_lock().await;
  stack.store().append_control_fact(&guard, session_id, close).await?;
  Ok(())
}

/// The `task_reopened` facts of `session_id`, in log order.
fn reopened_facts(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    stack
      .store()
      .load_all_facts(session_id)?
      .into_iter()
      .filter(|event| event["type"] == event_types::TASK_REOPENED)
      .map(|event| event.to_value())
      .collect(),
  )
}

/// Asserts that a refused relay left `session_id` archived, with no restore record and no admitted message.
fn assert_still_archived(stack: &Stack, session_id: &str) -> anyhow::Result<()> {
  assert_eq!(stack.store().task_state(session_id)?, "archived");
  assert!(
    reopened_facts(stack, session_id)?.is_empty(),
    "a refused relay writes no restore record"
  );
  assert!(admitted_messages(stack, session_id)?.is_empty(), "a refused relay admits no message");
  Ok(())
}

/// Admits the operator's `content` to `session_id` and dispatches it, so that its turn launches as the product's does.
async fn user_turn(stack: &Stack, session_id: &str, content: &str) -> anyhow::Result<()> {
  user_message(stack, session_id, content).await?;
  stack.dispatch.dispatch_pending(session_id).await?;
  Ok(())
}

/// Waits until `scripts` has launched `launches` runs and every run of `session_id` has ended. A user message starts its
/// run after the call returns, so the launch count is the wait, and the run records settle after it.
async fn settle_launches(
  stack: &Stack,
  scripts: &Scripts,
  session_id: &str,
  launches: usize,
) -> anyhow::Result<()> {
  settle_until(|| Ok(scripts.builds().len() >= launches)).await?;
  settle_runs(stack, session_id).await
}

/// Asserts that one relay from `manager` reopened the archived `child`: one restore record whose actor is the manager,
/// the message admitted once, and one turn on that message that resumes the conversation `native_id`.
async fn assert_relay_reopens(
  stack: &Stack,
  scripts: &Scripts,
  manager: &str,
  child: &str,
  native_id: &str,
) -> anyhow::Result<()> {
  let launches = scripts.builds().len();
  let (status, body) = relay(stack, manager, child, "continue the plan").await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(stack.store().task_state(child)?, "open");
  let reopens = reopened_facts(stack, child)?;
  assert_eq!(reopens.len(), 1, "{reopens:?}");
  assert_eq!(reopens[0]["actor"], manager);
  assert_eq!(reopens[0]["reason"], "agent message");
  let admitted = admitted_messages(stack, child)?;
  assert_eq!(admitted.len(), 1);
  settle_runs(stack, child).await?;
  let builds = scripts.builds();
  assert_eq!(builds.len(), launches + 1, "the relayed message runs exactly one turn");
  assert_eq!(
    builds[launches].launch.extra_flags,
    ["--resume", native_id],
    "the turn resumes the held conversation"
  );
  let input_id = text(&admitted[0], "id")?;
  let claims =
    stack.run_records(child)?.iter().filter(|run| run.input_event_ids.contains(&input_id)).count();
  assert_eq!(claims, 1, "one run claims the message");
  Ok(())
}

/// A child that archived itself is reopened by its manager's message, which runs once and resumes the child's
/// conversation.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_reopens_a_child_that_archived_itself_and_resumes_its_conversation()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    native_result_script("child-native", "first turn"),
    result_script("second turn"),
  ]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_turn(&stack, &child.id, "start the plan").await?;
  settle_launches(&stack, &scripts, &child.id, 1).await?;
  archive_with_actor(&stack, &child.id, control_events::ACTOR_SYSTEM).await?;
  assert_relay_reopens(&stack, &scripts, &root.id, &child.id, "child-native").await
}

/// A child that its manager archived is reopened by that manager's message, which runs once and resumes the child's
/// conversation.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_reopens_a_child_its_manager_archived_and_resumes_its_conversation()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    native_result_script("child-native", "first turn"),
    result_script("second turn"),
  ]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_turn(&stack, &child.id, "start the plan").await?;
  settle_launches(&stack, &scripts, &child.id, 1).await?;
  let authority = ArchiveAuthority::Agent { caller_task_id: root.id.clone() };
  stack
    .completion
    .archive_subtree(&child.id, Some("archive-child"), "archived by the root", &[], &[], &authority)
    .await?;
  assert_relay_reopens(&stack, &scripts, &root.id, &child.id, "child-native").await
}

/// A grandchild under an archived child is reopened, and so is the child, each with the manager's relay as actor.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_reopens_a_grandchild_under_an_archived_child() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![
    native_result_script("grand-native", "first turn"),
    result_script("second turn"),
  ]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  let grandchild =
    node(&stack, "grandchild", Some(&child.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_turn(&stack, &grandchild.id, "start the plan").await?;
  settle_launches(&stack, &scripts, &grandchild.id, 1).await?;
  let authority = ArchiveAuthority::Agent { caller_task_id: root.id.clone() };
  stack
    .completion
    .archive_subtree(&child.id, Some("archive-child"), "archived by the root", &[], &[], &authority)
    .await?;
  assert_eq!(stack.store().task_state(&grandchild.id)?, "archived");
  assert_relay_reopens(&stack, &scripts, &root.id, &grandchild.id, "grand-native").await?;
  let child_reopens = reopened_facts(&stack, &child.id)?;
  assert_eq!(child_reopens.len(), 1, "{child_reopens:?}");
  assert_eq!(child_reopens[0]["actor"], root.id);
  Ok(())
}

/// A child that the user archived stays closed to the relay, and the refusal names the user's Unarchive click.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_refuses_a_session_the_user_archived() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  stack
    .completion
    .archive_subtree(
      &child.id,
      Some("archive-child"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await?;

  let (status, body) = relay(&stack, &root.id, &child.id, "status please").await?;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  let detail = text(&body, "detail")?;
  assert!(detail.contains("archived by the user"), "{detail}");
  assert!(detail.contains(&format!("Unarchive click on {}", child.id)), "{detail}");
  assert_still_archived(&stack, &child.id)?;
  assert!(scripts.builds().is_empty());
  Ok(())
}

/// A child below an ancestor that the user archived stays closed to the relay, even when the child itself was archived
/// by its manager, and the refusal names the ancestor.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_refuses_a_child_below_an_ancestor_the_user_archived() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let middle = node(&stack, "middle", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&middle.id), TaskProfile::Manager, BACKEND_ID).await?;
  let authority = ArchiveAuthority::Agent { caller_task_id: middle.id.clone() };
  stack
    .completion
    .archive_subtree(
      &child.id,
      Some("archive-child"),
      "archived by the middle",
      &[],
      &[],
      &authority,
    )
    .await?;
  archive_with_actor(&stack, &middle.id, control_events::ACTOR_USER).await?;

  let (status, body) = relay(&stack, &root.id, &child.id, "status please").await?;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  let detail = text(&body, "detail")?;
  assert!(detail.contains(&format!("sits below {}", middle.id)), "{detail}");
  assert!(detail.contains(&format!("Unarchive click on {}", child.id)), "{detail}");
  assert_still_archived(&stack, &child.id)?;
  assert_eq!(stack.store().task_state(&middle.id)?, "archived");
  Ok(())
}

/// An archive record that names no actor is refused the way a user's archive is.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_refuses_an_archive_record_that_names_no_actor() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  archive_without_actor(&stack, &child.id).await?;

  let (status, body) = relay(&stack, &root.id, &child.id, "status please").await?;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  let detail = text(&body, "detail")?;
  assert!(detail.contains(&format!("Unarchive click on {}", child.id)), "{detail}");
  assert_still_archived(&stack, &child.id)
}

/// A session outside the sender's subtree stays refused, though its own manager archived it, and nothing is restored.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_outside_the_callers_subtree_restores_nothing() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let caller = node(&stack, "caller", None, TaskProfile::Manager, BACKEND_ID).await?;
  let other = node(&stack, "other", None, TaskProfile::Manager, BACKEND_ID).await?;
  let target = node(&stack, "target", Some(&other.id), TaskProfile::Manager, BACKEND_ID).await?;
  let authority = ArchiveAuthority::Agent { caller_task_id: other.id.clone() };
  stack
    .completion
    .archive_subtree(
      &target.id,
      Some("archive-target"),
      "archived by its manager",
      &[],
      &[],
      &authority,
    )
    .await?;

  let (status, body) = relay(&stack, &caller.id, &target.id, "status please").await?;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  assert_eq!(text(&body, "detail")?, ended_detail(&target.id));
  assert_still_archived(&stack, &target.id)
}

/// An archived worker stays ended for its manager's message, and the refusal keeps the dispatch advice.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_refuses_an_archived_worker_as_before() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let worker = node(&stack, "worker", Some(&root.id), TaskProfile::Worker, BACKEND_ID).await?;
  let authority = ArchiveAuthority::Agent { caller_task_id: root.id.clone() };
  stack
    .completion
    .archive_subtree(
      &worker.id,
      Some("archive-worker"),
      "archived by the root",
      &[],
      &[],
      &authority,
    )
    .await?;

  let (status, body) = relay(&stack, &root.id, &worker.id, "status please").await?;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  assert_eq!(text(&body, "detail")?, ended_detail(&worker.id));
  assert_still_archived(&stack, &worker.id)
}

/// A `--no-wake` message reopens nothing, and its refusal names the send without the flag.
#[tokio::test]
#[ignore = "integration"]
async fn session_send_no_wake_to_an_archived_child_reopens_nothing() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  archive_with_actor(&stack, &child.id, control_events::ACTOR_SYSTEM).await?;

  let body_in =
    json!({"target_session_id": &child.id, "content": "status please", "no_wake": true});
  let (status, body) = relay_as(&stack, Some(&root.id), body_in).await?;
  assert_eq!(status, StatusCode::CONFLICT, "{body}");
  assert!(
    text(&body, "detail")?.contains("a message without --no-wake reopens the session"),
    "{body}"
  );
  assert_still_archived(&stack, &child.id)
}

/// Two relays at the same time restore the child once, and each message is delivered and claimed by one run.
#[tokio::test]
#[ignore = "integration"]
async fn concurrent_session_sends_restore_the_child_once_and_deliver_each_message_once()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("first update"), result_script("second update")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  let authority = ArchiveAuthority::Agent { caller_task_id: root.id.clone() };
  stack
    .completion
    .archive_subtree(&child.id, Some("archive-child"), "archived by the root", &[], &[], &authority)
    .await?;

  let (first, second) = tokio::join!(
    relay(&stack, &root.id, &child.id, "first update"),
    relay(&stack, &root.id, &child.id, "second update")
  );
  for (status, body) in [first?, second?] {
    assert_eq!(status, StatusCode::OK, "{body}");
  }
  assert_eq!(reopened_facts(&stack, &child.id)?.len(), 1);
  let admitted = admitted_messages(&stack, &child.id)?;
  assert_eq!(admitted.len(), 2);
  settle_runs(&stack, &child.id).await?;
  let claimed: Vec<String> =
    stack.run_records(&child.id)?.into_iter().flat_map(|run| run.input_event_ids).collect();
  for message in &admitted {
    let input_id = text(message, "id")?;
    assert_eq!(claimed.iter().filter(|id| **id == input_id).count(), 1, "{message}");
  }
  Ok(())
}

/// The user's message to a session the user archived restores it, as before, with the user as actor.
#[tokio::test]
#[ignore = "integration"]
async fn user_message_reopens_a_session_the_user_archived() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("first turn"), result_script("second turn")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let root = node(&stack, "root", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&root.id), TaskProfile::Manager, BACKEND_ID).await?;
  user_turn(&stack, &child.id, "start the plan").await?;
  settle_launches(&stack, &scripts, &child.id, 1).await?;
  stack
    .completion
    .archive_subtree(
      &child.id,
      Some("archive-child"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await?;
  user_turn(&stack, &child.id, "back to work").await?;
  assert_eq!(stack.store().task_state(&child.id)?, "open");
  let reopens = reopened_facts(&stack, &child.id)?;
  assert_eq!(reopens.len(), 1, "{reopens:?}");
  assert_eq!(reopens[0]["actor"], "user");
  assert_eq!(reopens[0]["reason"], "user message");
  settle_launches(&stack, &scripts, &child.id, 2).await?;
  Ok(())
}

/// A relay admits one `agent_message` into the target, carrying the sender's identity, and dispatch starts the
/// target's turn with it.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_relay_admits_and_dispatches_a_task_input() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("status received")]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let caller = node(&stack, "caller", None, TaskProfile::Manager, BACKEND_ID).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager, BACKEND_ID).await?;

  let (status, body) = relay(&stack, &caller.id, &target.id, "status please").await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body, json!({"status": "accepted"}));
  let admitted = admitted_messages(&stack, &target.id)?;
  assert_eq!(admitted.len(), 1);
  assert_eq!(admitted[0]["content"], "status please");
  assert_eq!(admitted[0]["from_session"], caller.id);
  assert_eq!(admitted[0]["from_session_name"], caller.name);
  settle_runs(&stack, &target.id).await?;
  let input_id = text(&admitted[0], "id")?;
  let turns = stack
    .run_records(&target.id)?
    .into_iter()
    .filter(|run| run.kind == RunKind::ManagerTurn)
    .collect::<Vec<_>>();
  assert!(
    turns.iter().any(|run| run.input_event_ids.contains(&input_id)),
    "a turn claims the relayed input"
  );
  Ok(())
}

/// The removed `idle` field is refused with 422 as a field the request model does not name, even from the target's
/// task parent, and admits nothing.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_refuses_the_removed_idle_field() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let parent = node(&stack, "parent", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&parent.id), TaskProfile::Manager, BACKEND_ID).await?;

  let body = json!({"target_session_id": child.id, "content": "keep waiting", "idle": true});
  let (status, response) = relay_as(&stack, Some(&parent.id), body).await?;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
  assert!(admitted_messages(&stack, &child.id)?.is_empty());
  Ok(())
}

/// A session message that names no caller is refused with 422, whether or not it is sent `no_wake`.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_without_a_caller_is_refused_with_422() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let parent = node(&stack, "parent", None, TaskProfile::Manager, BACKEND_ID).await?;
  let child = node(&stack, "child", Some(&parent.id), TaskProfile::Manager, BACKEND_ID).await?;

  for body in [
    json!({"target_session_id": child.id, "content": "status please"}),
    json!({"target_session_id": child.id, "content": "keep waiting", "no_wake": true}),
  ] {
    let (status, response) = relay_as(&stack, None, body).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
  }
  assert!(admitted_messages(&stack, &child.id)?.is_empty());
  Ok(())
}

/// A field the request model does not name is refused with 422.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_request_rejects_extra_fields() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let caller = node(&stack, "caller", None, TaskProfile::Manager, BACKEND_ID).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager, BACKEND_ID).await?;
  let body = json!({
    "target_session_id": target.id,
    "content": "status please",
    "surprise": "field",
  });

  let (status, response) = relay_as(&stack, Some(&caller.id), body).await?;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
  assert!(admitted_messages(&stack, &target.id)?.is_empty());
  Ok(())
}

/// 2000 CJK ideographs weigh exactly the limit, so the relay is accepted and admits one `agent_message`.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_accepts_a_message_at_the_weighted_limit() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let caller = node(&stack, "caller", None, TaskProfile::Manager, BACKEND_ID).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager, BACKEND_ID).await?;
  let content = "一".repeat(2000);

  let (status, body) = relay(&stack, &caller.id, &target.id, &content).await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body, json!({"status": "accepted"}));
  let admitted = admitted_messages(&stack, &target.id)?;
  assert_eq!(admitted.len(), 1);
  assert_eq!(admitted[0]["content"], content.as_str());
  Ok(())
}

/// 2001 CJK ideographs weigh 4002, so the relay answers 422 with the measured length and the limit, and the target
/// gains no input.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_refuses_a_message_over_the_weighted_limit() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let caller = node(&stack, "caller", None, TaskProfile::Manager, BACKEND_ID).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager, BACKEND_ID).await?;

  let (status, body) = relay(&stack, &caller.id, &target.id, &"一".repeat(2001)).await?;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert_eq!(
    body["detail"],
    "Message is 4002 weighted characters; the limit is 4000.\n\
     CJK characters, CJK punctuation, and fullwidth characters count 2.\n\
     Write the long content to a file. Send a short message with the conclusion,\n\
     the request, and the file path."
  );
  assert!(admitted_messages(&stack, &target.id)?.is_empty());
  assert!(stack.dispatch.pending_inputs(&target.id)?.is_empty());
  Ok(())
}

/// 4001 ASCII characters weigh 4001, so the relay answers 422 and writes nothing to the target.
#[tokio::test]
#[ignore = "integration"]
async fn session_message_refuses_an_over_limit_ascii_message() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let caller = node(&stack, "caller", None, TaskProfile::Manager, BACKEND_ID).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager, BACKEND_ID).await?;

  let (status, body) = relay(&stack, &caller.id, &target.id, &"a".repeat(4001)).await?;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(text(&body, "detail")?.contains("4001"), "{body}");
  assert!(admitted_messages(&stack, &target.id)?.is_empty());
  Ok(())
}

/// Replaying a closed child that has no work run returns 409 Conflict naming the closed child and `--request-id`,
/// and launches nothing.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_closed_child_returns_409_and_launches_nothing() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string()]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;

  let closed_child = stack
    .store()
    .create_task(
      CreateTask {
        request_id: "closed-child-req".to_string(),
        task_parent_id: Some(manager.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec {
          goal: task_spec_markdown("## Goal\n\nfix the thing"),
          repo_path: Some(repo.display().to_string()),
          base_branch: Some("main".to_string()),
          task_type: Some(TaskType::Implement),
          keep_worktree: false,
          cold_read: None,
          approver: TaskApprover::User,
          improve_host: None,
          needs_images: false,
          force_push_branch: None,
        }),
        name: None,
        // The replay below resolves to the pool, so the closed child names the pool too and reaches the closed refusal.
        backend: Some(ROTATION_POOL_ID.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let lock = stack.store().control_lock().await;
  let close = control_events::build_control_event(
    "task_closed",
    control_events::ACTOR_USER,
    &closed_child.id,
    None,
    None,
    [
      ("outcome".to_string(), json!("cancelled")),
      ("summary".to_string(), json!("cancelled before run")),
    ],
  );
  stack.store().append_control_fact(&lock, &closed_child.id, close).await?;
  drop(lock);

  let router = routes::routes(&stack.tasks);
  let mut body = delegate_body(&manager.id, &repo, "implement");
  body["request_id"] = json!("closed-child-req");
  let (status, response) = post_delegate(&router, body).await?;
  assert_eq!(status, StatusCode::CONFLICT, "{response}");
  let detail = text(&response, "detail")?;
  assert!(detail.contains(&closed_child.id), "detail should name closed child: {detail}");
  assert!(detail.contains("--request-id"), "detail should mention --request-id: {detail}");
  assert!(scripts.builds().is_empty());
  assert!(stack.run_records(&closed_child.id)?.is_empty());

  // Passing a fresh request_id delegates a new worker normally.
  let mut fresh = delegate_body(&manager.id, &repo, "implement");
  fresh["request_id"] = json!("fresh-req");
  let (fresh_status, fresh_response) = post_delegate(&router, fresh).await?;
  assert_eq!(fresh_status, StatusCode::OK, "{fresh_response}");
  assert_launched_in_pool(&stack, &guard, &fresh_response, BACKEND_ID).await?;
  Ok(())
}

/// A repeat of a finished worker's delegation, sent with the same spec and no request id, answers 409 Conflict naming
/// the finished child and starts no run. A spec-only delegation derives its request id from the spec, so the repeat
/// resolves to the finished child; the same spec with a new request id starts a new worker.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_repeat_of_finished_child_returns_409_and_starts_no_run() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string(), HANG.to_string()]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);

  let body = delegate_body(&manager.id, &repo, "implement");
  let (status, first) = post_delegate(&router, body.clone()).await?;
  assert_eq!(status, StatusCode::OK, "{first}");
  let child = text(&first, "session_id")?;
  let lock = stack.store().control_lock().await;
  let close = control_events::build_control_event(
    "task_closed",
    control_events::ACTOR_USER,
    &child,
    None,
    None,
    [("outcome".to_string(), json!("completed")), ("summary".to_string(), json!("finished"))],
  );
  stack.store().append_control_fact(&lock, &child, close).await?;
  drop(lock);
  let runs = stack.run_records(&child)?.len();

  let (repeat_status, repeat) = post_delegate(&router, body).await?;
  assert_eq!(repeat_status, StatusCode::CONFLICT, "{repeat}");
  let detail = text(&repeat, "detail")?;
  assert!(detail.contains(&child) && detail.contains("--request-id"), "{detail}");
  assert_eq!(stack.run_records(&child)?.len(), runs);

  let mut fresh = delegate_body(&manager.id, &repo, "implement");
  fresh["request_id"] = json!("repeat-with-new-request");
  let (fresh_status, fresh_response) = post_delegate(&router, fresh).await?;
  assert_eq!(fresh_status, StatusCode::OK, "{fresh_response}");
  assert_launched_in_pool(&stack, &guard, &fresh_response, BACKEND_ID).await?;
  Ok(())
}

/// A request id that names an open child, sent again with the same spec, returns that child and its run and launches
/// no second process.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_replay_with_the_same_request_id_and_spec_returns_the_open_child()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string()]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);

  let mut body = delegate_body(&manager.id, &repo, "implement");
  body["request_id"] = json!("replay-req");
  let (status, first) = post_delegate(&router, body.clone()).await?;
  assert_eq!(status, StatusCode::OK, "{first}");
  assert_launched_in_pool(&stack, &guard, &first, BACKEND_ID).await?;

  let mut changed = body.clone();
  changed["needs_images"] = json!(true);
  let (status, refused) = post_delegate(&router, changed).await?;
  assert_eq!(status, StatusCode::CONFLICT, "{refused}");
  let (replay_status, replay) = post_delegate(&router, body).await?;
  assert_eq!(replay_status, StatusCode::OK, "{replay}");
  assert_eq!(replay["session_id"], first["session_id"]);
  assert_eq!(replay["run_id"], first["run_id"]);
  assert_eq!(scripts.builds().len(), 1, "one process for the request and its replay");
  Ok(())
}

/// A request id that names an open child, sent with a different spec, answers 409 naming the child and starts nothing:
/// the child keeps its first spec, and no second process or run is recorded.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_reused_request_id_with_a_different_spec_is_refused_while_the_child_runs()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string(), HANG.to_string()]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);

  let original = task_spec_markdown("## Goal\n\nfix the thing");
  let mut body = delegate_body(&manager.id, &repo, "implement");
  body["description"] = json!(original);
  body["request_id"] = json!("reused-req");
  let (status, first) = post_delegate(&router, body).await?;
  assert_eq!(status, StatusCode::OK, "{first}");
  assert_launched_in_pool(&stack, &guard, &first, BACKEND_ID).await?;
  let child = text(&first, "session_id")?;
  let runs = stack.run_records(&child)?.len();

  let mut other = delegate_body(&manager.id, &repo, "implement");
  other["description"] = json!(task_spec_markdown("## Goal\n\nfix a different thing"));
  other["request_id"] = json!("reused-req");
  let (other_status, refused) = post_delegate(&router, other).await?;
  assert_eq!(other_status, StatusCode::CONFLICT, "{refused}");
  let detail = text(&refused, "detail")?;
  assert!(detail.contains(&child) && detail.contains("--request-id"), "{detail}");
  assert_eq!(scripts.builds().len(), 1, "the refused spec launches no process");
  assert_eq!(stack.run_records(&child)?.len(), runs, "the refused spec records no run");
  assert_eq!(
    session_of(&stack, &child).await?.task.expect("the child keeps its spec").goal,
    original
  );
  Ok(())
}

/// A request id that names an open child, sent with a different backend, answers 409 naming the child and the backend,
/// and starts nothing: the child keeps its first backend and spec, and no second process or run is recorded.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_reused_request_id_with_a_different_backend_is_refused_while_the_child_runs()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string(), HANG.to_string()]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);

  let mut body = with_backend(delegate_body(&manager.id, &repo, "implement"), "codex-o3");
  body["request_id"] = json!("reused-backend-req");
  let (status, first) = post_delegate(&router, body).await?;
  assert_eq!(status, StatusCode::OK, "{first}");
  assert_launched_on(&stack, &guard, &first, "codex-o3").await?;
  let child = text(&first, "session_id")?;
  let runs = stack.run_records(&child)?.len();

  let mut other = with_backend(delegate_body(&manager.id, &repo, "implement"), "kimi-k2.5");
  other["request_id"] = json!("reused-backend-req");
  let (other_status, refused) = post_delegate(&router, other).await?;
  assert_eq!(other_status, StatusCode::CONFLICT, "{refused}");
  let detail = text(&refused, "detail")?;
  assert!(detail.contains(&child) && detail.contains("different backend"), "{detail}");
  assert_eq!(scripts.builds().len(), 1, "the refused backend launches no process");
  assert_eq!(stack.run_records(&child)?.len(), runs, "the refused backend records no run");
  let stored = session_of(&stack, &child).await?;
  assert_eq!(stored.backend, "codex-o3", "the child keeps its first backend");
  assert_eq!(
    stored.task.expect("the child keeps its spec").goal,
    task_spec_markdown("## Goal\n\nfix the thing")
  );
  Ok(())
}

/// Dropping the HTTP client connection while `delegate_task` is mid-route does not cancel the spawned delegation:
/// child creation, work-run registration, process launch, and `task_delegated` still complete.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_task_completes_when_client_disconnects_mid_route() -> anyhow::Result<()> {
  use tokio::io::AsyncWriteExt;

  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string()]);
  let stack = stack_with(&scripts, &OPTIONS, &["opus"]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "opus").await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;

  let started = dir.path().join("route_started");
  let release = dir.path().join("route_release");
  let router_script = stack.cfg.charliebot_home.join("barrier-router.sh");
  std::fs::write(
    &router_script,
    format!(
      "set -eu\ncat >/dev/null\ntouch '{started}'\ni=0\nwhile [ ! -f '{release}' ] && [ $i -lt 500 ]; do\n  sleep 0.01\n  i=$((i + 1))\ndone\nprintf '%s' '{{\"routed\":true,\"backends\":[\"kimi-k2.5\"],\"reason\":\"detached route\"}}'\n",
      started = started.display(),
      release = release.display(),
    ),
  )?;
  let mut cfg = (*stack.cfg).clone();
  cfg.backends.routing = Some(charliebot_core::config::RoutingConfig {
    command: vec!["/bin/sh".to_string(), router_script.display().to_string()],
  });
  stack.replace_config(cfg)?;

  let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
  let addr = listener.local_addr()?;
  let router = routes::routes(&stack.tasks);
  let server = tokio::spawn(async move {
    let _ = axum::serve(listener, router).await;
  });

  let mut body = delegate_body(&manager.id, &repo, "implement");
  body["request_id"] = json!("disconnect-mid-route");
  let payload = serde_json::to_vec(&body)?;
  let http_request = format!(
    "POST /api/internal/delegate HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer synthetic-access-key\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
    payload.len()
  );
  let mut stream = tokio::net::TcpStream::connect(addr).await?;
  stream.write_all(http_request.as_bytes()).await?;
  stream.write_all(&payload).await?;
  stream.flush().await?;

  settle_until(|| Ok(started.exists())).await?;
  drop(stream);
  std::fs::write(&release, b"go")?;

  let child_id = control_events::stable_task_id(Some(&manager.id), "disconnect-mid-route");
  let run_id = control_events::stable_run_id(&child_id, "disconnect-mid-route:work");
  track_launch(&stack, &guard, &child_id, &run_id).await?;
  assert_eq!(session_of(&stack, &child_id).await?.backend, "kimi-k2.5");
  assert_eq!(run_of(&stack, &child_id, &run_id)?.backend.as_deref(), Some("kimi-k2.5"));
  settle_until(|| {
    Ok(stack.run_events(&manager.id)?.iter().any(|event| {
      event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(event_types::TASK_DELEGATED)
        && event.get("thread_id").and_then(charliebot_store::compact::CompactValue::as_str)
          == Some(run_id.as_str())
    }))
  })
  .await?;

  server.abort();
  Ok(())
}

/// Dropping the request future while `delegate_task_tree` awaits `control_lock` still completes child creation,
/// work-run registration, and launch once the lock is released, without exposing an intermediate child without a run.
#[tokio::test]
#[ignore = "integration"]
async fn delegate_task_completes_when_future_dropped_under_control_lock() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let scripts = Scripts::new(vec![HANG.to_string()]);
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);

  let mut body = delegate_body(&manager.id, &repo, "implement");
  body["request_id"] = json!("drop-under-lock");
  let lock = stack.store().control_lock().await;
  let timed_out =
    tokio::time::timeout(std::time::Duration::from_millis(50), post_delegate(&router, body)).await;
  assert!(timed_out.is_err(), "request must block on control_lock until dropped");
  assert!(
    stack.store().child_ids(&manager.id)?.is_empty(),
    "no child exists before delegate acquires control_lock"
  );
  drop(lock);

  let child_id = control_events::stable_task_id(Some(&manager.id), "drop-under-lock");
  let run_id = control_events::stable_run_id(&child_id, "drop-under-lock:work");
  track_launch(&stack, &guard, &child_id, &run_id).await?;
  settle_until(|| {
    Ok(stack.run_events(&manager.id)?.iter().any(|event| {
      event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(event_types::TASK_DELEGATED)
        && event.get("thread_id").and_then(charliebot_store::compact::CompactValue::as_str)
          == Some(run_id.as_str())
    }))
  })
  .await?;
  Ok(())
}

/// A task spec whose `## Source Files` section names each of `sources`.
fn spec_with_sources(sources: &[String]) -> String {
  let entries: String = sources.iter().map(|source| format!("- {source}\n")).collect();
  format!(
    "## Goal\n\nsynthetic task\n\n## Source Files\n{entries}\n## Expected Outputs\n- (none)\n"
  )
}

/// The route refuses a repository task whose source is the target repository or a local copy of it, and that refusal
/// names no child. The copy shares the origin's address, so it is the same repository to the check.
#[tokio::test]
#[ignore = "integration"]
async fn a_source_in_a_local_copy_of_the_target_repository_is_refused_by_the_route()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, origin) = init_repo_with_origin(dir.path())?;
  std::fs::create_dir_all(repo.join("src"))?;
  std::fs::write(repo.join("src/code.rs"), "code\n")?;
  let copy = dir.path().join("copy");
  synthetic_git(
    dir.path(),
    &["clone", "-q", &origin.display().to_string(), &copy.display().to_string()],
  )?;
  std::fs::create_dir_all(copy.join("src"))?;
  std::fs::write(copy.join("src/code.rs"), "code\n")?;
  let scripts = Scripts::new(Vec::new());
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  let router = routes::routes(&stack.tasks);

  for source in [repo.join("src/code.rs"), copy.join("src/code.rs")] {
    let mut body = delegate_body(&manager.id, &repo, "implement");
    body["description"] = json!(spec_with_sources(&[source.display().to_string()]));
    let (status, response) = post_delegate(&router, body).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{source:?}: {response}");
    assert!(
      text(&response, "detail")?.contains("in the task body relative to the worktree"),
      "{response}"
    );
  }
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  Ok(())
}

/// The route refuses a repo-less implement that names a path in a checkout under `paths.workspace_dirs`, and names no
/// child.
#[tokio::test]
#[ignore = "integration"]
async fn a_repo_less_implement_naming_a_workspace_checkout_is_refused_by_the_route()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let workspace = dir.path().join("workspace");
  let checkout = workspace.join("project");
  std::fs::create_dir_all(checkout.join("src"))?;
  synthetic_git(&checkout, &["init", "-q"])?;
  let scripts = Scripts::new(Vec::new());
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let mut cfg = (*stack.cfg).clone();
  cfg.paths.workspace_dirs = vec![workspace.display().to_string()];
  stack.replace_config(cfg)?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Fix the project.").await?;
  let router = routes::routes(&stack.tasks);

  let named = checkout.join("src/lib.rs").display().to_string();
  let body = json!({
    "session_id": manager.id,
    "description": spec_with_sources(&[]).replace("## Goal\n\nsynthetic task", &format!("## Goal\n\nFix {named}")),
    "task_type": "implement",
    "repo_path": null,
    "base_branch": null,
  });
  let (status, response) = post_delegate(&router, body).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  assert!(text(&response, "detail")?.contains("under paths.workspace_dirs"), "{response}");
  assert!(stack.store().child_ids(&manager.id)?.is_empty());
  Ok(())
}

/// The requests the checks allow still delegate: a repository task whose source is a host file, a repo-less implement
/// that names only host paths, and a repo-less script-run that names a checkout's path.
#[tokio::test]
#[ignore = "integration"]
async fn sources_outside_the_repository_and_repo_less_script_runs_still_delegate()
-> anyhow::Result<()> {
  let dir = tempfile::tempdir()?;
  let (repo, _origin) = init_repo_with_origin(dir.path())?;
  let workspace = dir.path().join("workspace");
  let checkout = workspace.join("project");
  std::fs::create_dir_all(checkout.join("src"))?;
  synthetic_git(&checkout, &["init", "-q"])?;
  let scripts = Scripts::new((0..3).map(|n| result_script(&format!("done {n}"))).collect());
  let stack = stack_with(&scripts, &[BACKEND_ID], &[BACKEND_ID]).await?;
  let host_file = stack.home.path().join("LESSONS.md");
  std::fs::write(&host_file, "reference\n")?;
  let mut cfg = (*stack.cfg).clone();
  cfg.paths.workspace_dirs = vec![workspace.display().to_string()];
  stack.replace_config(cfg)?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, BACKEND_ID).await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);
  let checkout_path = checkout.join("src/lib.rs").display().to_string();

  let mut repo_task = delegate_body(&manager.id, &repo, "quick-edit");
  repo_task["description"] = json!(spec_with_sources(&[host_file.display().to_string()]));
  let cases = [
    (repo_task, "quick-edit with a host source"),
    (
      json!({
        "session_id": manager.id,
        "description": spec_with_sources(&[]).replace("synthetic task", &format!("Fix {}", host_file.display())),
        "task_type": "implement",
        "repo_path": null,
        "base_branch": null,
      }),
      "repo-less implement with a host path",
    ),
    (
      json!({
        "session_id": manager.id,
        "description": spec_with_sources(&[]).replace("synthetic task", &format!("Check {checkout_path}")),
        "task_type": "script-run",
        "repo_path": null,
        "base_branch": null,
      }),
      "repo-less script-run naming a checkout",
    ),
  ];
  for (body, label) in cases {
    let (status, response) = post_delegate(&router, body).await?;
    assert_eq!(status, StatusCode::OK, "{label}: {response}");
    settle_runs(&stack, &text(&response, "session_id")?).await?;
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn image_work_skips_blind_members_at_dispatch_and_after_quota() -> anyhow::Result<()> {
  use recovery_support::{script_option, script_option_without_image_reads};

  let spent = json!({
    "type": "result", "subtype": "success", "is_error": true, "api_error_status": 402,
    "result": "API Error: 402 litellm.BadRequestError: OpenAIException - Insufficient Balance",
  });
  let fail = format!("printf '%s\\n' '{spent}'; exit 1");
  let stack = Stack::start_with(
    vec![
      script_option("parent", &result_script("noted")),
      script_option_without_image_reads("blind", &result_script("unexpected")),
      script_option("first", &fail),
      script_option("second", &fail),
    ],
    ["blind", "first", "second"].map(str::to_string).to_vec(),
  )
  .await?;
  stack.write_access_key()?;
  let manager = node(&stack, "pm", None, TaskProfile::Manager, "parent").await?;
  user_message(&stack, &manager.id, "Take off. Ship the feature.").await?;
  let router = routes::routes(&stack.tasks);
  let mut body = verify_body(&manager.id);
  body["task_type"] = json!("script-run");
  body["needs_images"] = json!(true);
  let (status, refused) = post_delegate(&router, with_backend(body.clone(), "blind")).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
  let detail = text(&refused, "detail")?;
  assert!(detail.contains("blind") && detail.contains("image"), "{detail}");

  let (status, response) = post_delegate(&router, body).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let child = text(&response, "session_id")?;
  assert!(session_of(&stack, &child).await?.needs_images());
  settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
  let runs = stack.run_records(&child)?;
  assert_eq!(runs.len(), 2, "{runs:?}");
  let first = runs.iter().find(|run| run.retry_of_run_id.is_none()).unwrap();
  let second = runs.iter().find(|run| run.retry_of_run_id.as_ref() == Some(&first.id)).unwrap();
  assert_eq!(first.backend.as_deref(), Some("first"));
  assert_eq!(second.backend.as_deref(), Some("second"));
  let meta = session_of(&stack, &child).await?;
  assert!(charliebot_agents::model_pool::turn_member(&stack.pool, &stack.cfg, &meta)?.is_none());
  settle_runs(&stack, &manager.id).await
}
