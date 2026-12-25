//! Deferred delivery end to end: a `--no-wake` session message through the relay route, the claim by the next turn,
//! the boot recovery sweep, and the archive of a receiver that never read it. Each case drives `routes::routes` or the dispatcher on a synthetic
//! task tree whose turns are scripted processes.

mod recovery_support;

use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_store::metadata::{SessionMetadata, TaskApprover, TaskProfile, TaskSpec};
use charliebot_store::run_records::{self, RunKind, RunRecord};
use charliebot_store::{ChatEvent, CreateTask, TaskCaller};
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::dispatch::deferred_delivery;
use charliebot_tasks::routes;
use recovery_support::{
  BACKEND_ID, BACKEND_TYPE, Scripts, Stack, post_internal_as_operator, result_script, settle_until,
};
use serde_json::{Map, Value, json};

/// A stack whose one backend option serves `scripts` in launch order, with the operator's access key on disk.
async fn stack_with(scripts: &Scripts) -> anyhow::Result<Stack> {
  let stack =
    Stack::start_with(vec![scripts.option(BACKEND_ID, BACKEND_TYPE)], vec![BACKEND_ID.to_string()])
      .await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// A task node created under the operator's caller.
async fn node(
  stack: &Stack,
  request_id: &str,
  parent: Option<&str>,
  profile: TaskProfile,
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
          backend: Some(BACKEND_ID.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await?,
  )
}

/// One session message from `from` to `to` through the relay route, sent `--no-wake` when `no_wake` is set.
async fn relay(
  stack: &Stack,
  from: &str,
  to: &str,
  content: &str,
  no_wake: bool,
) -> anyhow::Result<(StatusCode, Value)> {
  let mut body = json!({"target_session_id": to, "content": content});
  if no_wake {
    body["no_wake"] = json!(true);
  }
  post_internal_as_operator(
    &routes::routes(&stack.tasks),
    "/api/internal/session-message",
    body,
    Some(from),
  )
  .await
}

/// A `--no-wake` message that the route must queue.
async fn queue(stack: &Stack, from: &str, to: &str, content: &str) -> anyhow::Result<()> {
  let (status, body) = relay(stack, from, to, content, true).await?;
  anyhow::ensure!(
    (status, &body) == (StatusCode::OK, &json!({"status": "queued"})),
    "the route queues it: {body}"
  );
  Ok(())
}

/// The `agent_message` events admitted into `session_id`, in order.
fn admitted(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<ChatEvent>> {
  let events = stack.run_events(session_id)?;
  Ok(
    events
      .into_iter()
      .filter(|event| event.to_value()["type"] == event_types::AGENT_MESSAGE)
      .collect(),
  )
}

fn id_of(event: &ChatEvent) -> String {
  event.to_value()["id"].as_str().expect("an admitted event has an id").to_string()
}

/// The manager turns of `session_id`, oldest first.
fn turns(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<RunRecord>> {
  Ok(
    stack
      .run_records(session_id)?
      .into_iter()
      .filter(|run| run.kind == RunKind::ManagerTurn)
      .collect(),
  )
}

/// Wait until `session_id` has `count` runs and each has its terminal fact.
async fn settle_turns(stack: &Stack, session_id: &str, count: usize) -> anyhow::Result<()> {
  settle_until(|| {
    let events = stack.run_events(session_id)?;
    let runs = stack.run_records(session_id)?;
    if runs.len() < count {
      return Ok(false);
    }
    for run in runs {
      if run_records::terminal_outcome(&events, &run.id)?.is_none() {
        return Ok(false);
      }
    }
    Ok(true)
  })
  .await
}

/// The header the prompt gives a deferred message from `sender`.
fn deferred_header(sender: &SessionMetadata, event: &ChatEvent) -> String {
  let sent =
    event.to_value()["timestamp"].as_str().expect("an admitted event has a timestamp").to_string();
  format!("[Message from session {}, sent --no-wake at {sent}]", sender.name)
}

/// A `--no-wake` message to an idle receiver starts no turn, blocks nothing, and survives a boot sweep unwoken. The
/// next ordinary message starts one turn that claims both, and the prompt marks the deferred one with its sender and
/// send time.
#[tokio::test]
#[ignore = "integration"]
async fn a_no_wake_message_waits_for_the_next_wake_and_rides_that_turn() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("read both")]);
  let stack = stack_with(&scripts).await?;
  let sender = node(&stack, "sender", None, TaskProfile::Manager).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager).await?;

  queue(&stack, &sender.id, &target.id, "the build is green").await?;
  let held = admitted(&stack, &target.id)?;
  assert_eq!(held.len(), 1, "the message is stored");
  assert!(deferred_delivery::is_deferred(&held[0]));
  assert!(stack.dispatch.pending_inputs(&target.id)?.is_empty(), "a held input asks for no turn");
  assert!(
    stack.dispatch.pending_input_blockers(&target.id)?.is_empty(),
    "a held input is not unfinished work"
  );
  assert_eq!(stack.dispatch.all_pending_inputs(&target.id)?.len(), 1);
  let decision = stack.dispatch.dispatch_pending(&target.id).await?;
  assert_eq!(decision["launch"], json!(false), "{decision}");
  stack.boot().await?;
  assert!(
    stack.run_records(&target.id)?.is_empty(),
    "neither the send nor the boot sweep starts a turn"
  );

  let (status, body) = relay(&stack, &sender.id, &target.id, "please rebase now", false).await?;
  assert_eq!((status, body), (StatusCode::OK, json!({"status": "accepted"})));
  settle_turns(&stack, &target.id, 1).await?;
  let messages = admitted(&stack, &target.id)?;
  let turns = turns(&stack, &target.id)?;
  assert_eq!(turns.len(), 1, "one turn carries both messages");
  for message in &messages {
    assert!(
      turns[0].input_event_ids.contains(&id_of(message)),
      "the turn claims {}",
      id_of(message)
    );
  }
  let builds = scripts.builds();
  assert_eq!(builds.len(), 1);
  let marked = format!("{} the build is green", deferred_header(&sender, &messages[0]));
  assert!(builds[0].prompt_contains(&marked), "the prompt marks the deferred message: {marked}");
  assert!(
    builds[0].prompt_contains(&format!("[Message from session {}] please rebase now", sender.name))
  );
  assert!(stack.dispatch.all_pending_inputs(&target.id)?.is_empty());
  stack.boot().await?;
  assert_eq!(stack.run_records(&target.id)?.len(), 1, "a later boot delivers nothing twice");
  Ok(())
}

/// Several `--no-wake` messages are all delivered, in send order, by the one turn the next wake starts.
#[tokio::test]
#[ignore = "integration"]
async fn several_no_wake_messages_are_delivered_in_order_in_one_turn() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("read all")]);
  let stack = stack_with(&scripts).await?;
  let sender = node(&stack, "sender", None, TaskProfile::Manager).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager).await?;
  for content in ["note one", "note two", "note three"] {
    queue(&stack, &sender.id, &target.id, content).await?;
  }
  assert!(stack.run_records(&target.id)?.is_empty());

  stack
    .dispatch
    .admit_input(&target.id, event_types::USER, "what changed?", "user", json!({}))
    .await?;
  stack.dispatch.dispatch_pending(&target.id).await?;
  settle_turns(&stack, &target.id, 1).await?;
  let turns = turns(&stack, &target.id)?;
  assert_eq!(turns.len(), 1);
  assert_eq!(
    turns[0].input_event_ids.len(),
    4,
    "the turn claims the three notes and the user message"
  );
  let build = &scripts.builds()[0];
  let prompt = build.prompt.lock().unwrap().clone().expect("the turn was sent a prompt");
  let places: Vec<usize> = ["note one", "note two", "note three", "what changed?"]
    .iter()
    .map(|text| prompt.find(text).unwrap_or_else(|| panic!("the prompt carries {text}: {prompt}")))
    .collect();
  assert!(places.is_sorted(), "the inputs keep their send order: {places:?}");
  Ok(())
}

/// A `--no-wake` message that arrives while a turn runs joins no running turn and starts none when that turn ends. The
/// next turn that another input starts claims it.
#[tokio::test]
#[ignore = "integration"]
async fn a_no_wake_message_that_arrives_mid_turn_waits_for_the_next_turn_and_starts_none()
-> anyhow::Result<()> {
  let slow = format!("sleep 1\n{}", result_script("first turn"));
  let scripts = Scripts::new(vec![slow, result_script("second turn")]);
  let stack = stack_with(&scripts).await?;
  let sender = node(&stack, "sender", None, TaskProfile::Manager).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager).await?;

  stack.dispatch.admit_input(&target.id, event_types::USER, "start", "user", json!({})).await?;
  stack.dispatch.dispatch_pending(&target.id).await?;
  settle_until(|| Ok(stack.run_records(&target.id)?.iter().any(|run| run.pid.is_some()))).await?;
  queue(&stack, &sender.id, &target.id, "fyi while you work").await?;
  let note = id_of(&admitted(&stack, &target.id)?[0]);
  settle_turns(&stack, &target.id, 1).await?;
  stack.dispatch.dispatch_pending(&target.id).await?;
  let first = turns(&stack, &target.id)?;
  assert_eq!(first.len(), 1, "the turn's end starts no turn for the held message");
  assert!(!first[0].input_event_ids.contains(&note), "the running turn does not claim it");
  assert!(stack.dispatch.pending_input_blockers(&target.id)?.is_empty());

  stack.dispatch.admit_input(&target.id, event_types::USER, "next", "user", json!({})).await?;
  stack.dispatch.dispatch_pending(&target.id).await?;
  settle_turns(&stack, &target.id, 2).await?;
  let all = turns(&stack, &target.id)?;
  assert_eq!(all.len(), 2);
  assert_eq!(
    all.iter().filter(|run| run.input_event_ids.contains(&note)).count(),
    1,
    "the next turn claims it once"
  );
  assert!(scripts.builds()[1].prompt_contains("fyi while you work"));
  Ok(())
}

/// A server that boots on a home with an undelivered `--no-wake` message starts no turn for it, on the boot sweep or
/// on a later one. The next wake delivers the message once, and a further boot delivers nothing.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_neither_wakes_the_receiver_nor_delivers_the_message_twice() -> anyhow::Result<()>
{
  let scripts = Scripts::new(vec![result_script("read after restart")]);
  let first = stack_with(&scripts).await?;
  let sender = node(&first, "sender", None, TaskProfile::Manager).await?;
  let target = node(&first, "target", None, TaskProfile::Manager).await?;
  queue(&first, &sender.id, &target.id, "survives the restart").await?;

  let next = Stack::start_on_home(
    first.home.clone(),
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.into()],
  )
  .await?;
  next.boot().await?;
  next.boot().await?;
  assert!(next.run_records(&target.id)?.is_empty(), "the boot sweep does not wake the receiver");
  let held = next.dispatch.all_pending_inputs(&target.id)?;
  assert_eq!(held.len(), 1);
  assert!(deferred_delivery::is_deferred(&held[0]), "the stored event keeps its mark");

  next
    .dispatch
    .admit_input(&target.id, event_types::USER, "anything new?", "user", json!({}))
    .await?;
  next.dispatch.dispatch_pending(&target.id).await?;
  settle_turns(&next, &target.id, 1).await?;
  next.boot().await?;
  let turns = turns(&next, &target.id)?;
  assert_eq!(turns.len(), 1);
  assert!(turns[0].input_event_ids.contains(&id_of(&held[0])));
  assert!(scripts.builds()[0].prompt_contains("survives the restart"));
  Ok(())
}

/// Any session that may message the target may send `--no-wake`: a sibling, a child and a worker are all queued.
#[tokio::test]
#[ignore = "integration"]
async fn any_sender_may_send_no_wake() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts).await?;
  let parent = node(&stack, "parent", None, TaskProfile::Manager).await?;
  let target = node(&stack, "target", Some(&parent.id), TaskProfile::Manager).await?;
  let sibling = node(&stack, "sibling", Some(&parent.id), TaskProfile::Manager).await?;
  let child = node(&stack, "child", Some(&target.id), TaskProfile::Manager).await?;
  let worker = node(&stack, "worker", Some(&target.id), TaskProfile::Worker).await?;

  for sender in [&parent, &sibling, &child, &worker] {
    queue(&stack, &sender.id, &target.id, &format!("note from {}", sender.name)).await?;
  }
  let senders: Vec<Value> = admitted(&stack, &target.id)?
    .iter()
    .map(|event| event.to_value()["from_session"].clone())
    .collect();
  assert_eq!(senders, [json!(parent.id), json!(sibling.id), json!(child.id), json!(worker.id)]);
  assert!(stack.run_records(&target.id)?.is_empty());
  Ok(())
}

/// A `--no-wake` message does not keep its receiver open. When the receiver is archived before a turn reads it, the
/// archive goes through, no turn claims the message, nobody is woken, and the event stays in the receiver's log with
/// its sender and its mark.
#[tokio::test]
#[ignore = "integration"]
async fn a_receiver_archived_with_an_unread_no_wake_message_keeps_it_in_its_log()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![]);
  let stack = stack_with(&scripts).await?;
  let sender = node(&stack, "sender", None, TaskProfile::Manager).await?;
  let target = node(&stack, "target", None, TaskProfile::Manager).await?;
  queue(&stack, &sender.id, &target.id, "the nightly run moved to 02:00").await?;

  stack
    .completion
    .archive_subtree(
      &target.id,
      Some("archive-with-held"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await?;
  assert_eq!(
    stack.store().task_state(&target.id)?,
    "archived",
    "the message does not block the archive"
  );
  stack.boot().await?;

  assert!(stack.run_records(&target.id)?.is_empty(), "no turn claimed the message");
  assert!(stack.run_records(&sender.id)?.is_empty(), "the sender is not woken");
  let kept = admitted(&stack, &target.id)?;
  assert_eq!(kept.len(), 1, "the message stays in the closed session's log");
  let kept = kept[0].to_value();
  assert_eq!(kept["content"], "the nightly run moved to 02:00");
  assert_eq!(kept["from_session"], json!(sender.id));
  assert_eq!(kept[event_types::NO_WAKE], json!(true));
  Ok(())
}

/// An operator's archive of a child writes the child's report into the parent's log as a deferred input. The archive
/// starts no parent turn. The parent's next turn, started by another input, claims the report, and the prompt marks it
/// with its send time.
#[tokio::test]
#[ignore = "integration"]
async fn an_operator_archive_report_waits_for_the_parents_next_turn() -> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("read the report")]);
  let stack = stack_with(&scripts).await?;
  let parent = node(&stack, "parent", None, TaskProfile::Manager).await?;
  let child = node(&stack, "child", Some(&parent.id), TaskProfile::Manager).await?;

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
  stack.boot().await?;
  assert!(
    stack.run_records(&parent.id)?.is_empty(),
    "the operator's archive starts no parent turn"
  );
  assert!(stack.dispatch.pending_inputs(&parent.id)?.is_empty(), "the report asks for no turn");
  let held = stack.dispatch.all_pending_inputs(&parent.id)?;
  assert_eq!(held.len(), 1, "the report waits in the parent's log");
  assert_eq!(held[0].to_value()["type"], event_types::CHILD_REPORT);
  assert!(deferred_delivery::is_deferred(&held[0]));

  stack
    .dispatch
    .admit_input(&parent.id, event_types::USER, "what changed?", "user", json!({}))
    .await?;
  stack.dispatch.dispatch_pending(&parent.id).await?;
  settle_turns(&stack, &parent.id, 1).await?;
  let turns = turns(&stack, &parent.id)?;
  assert_eq!(turns.len(), 1, "the next input starts one turn");
  assert!(turns[0].input_event_ids.contains(&id_of(&held[0])), "the turn claims the report");
  let sent =
    held[0].to_value()["timestamp"].as_str().expect("a report has a timestamp").to_string();
  let marked = format!("sent --no-wake at {sent} | outcome archived] archived by the user");
  assert!(
    scripts.builds()[0].prompt_contains(&marked),
    "the prompt marks the deferred report: {marked}"
  );
  Ok(())
}
