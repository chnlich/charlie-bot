//! A manager's first turn after its managed instructions changed, and after its backend changed. On a backend that
//! reloads instructions into a resumed conversation, the turn resumes the held conversation and its launch prompt opens
//! with a note that names the changed blocks. On a backend that keeps its first instruction text, the turn starts a
//! fresh conversation: the reset note opens the launch prompt with the reason and the orientation order, and names no
//! Goal. The session's Goal lines sit at the end of the system prompt the run saves. A pool session whose conversation
//! ran on a backend the turn replaces starts a fresh conversation with the handoff summary of its previous turn, unless
//! a user switch into the pool came after that turn.

use std::fs;
use std::time::{Duration, Instant};

use charliebot_core::config::{PoolBilling, PoolConfig, PoolMember, PoolRule};
use charliebot_core::event_types;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec, TaskType};
use charliebot_store::run_records::{LAUNCH_TEXT_FILENAME, SNAPSHOT_FILENAME};
use charliebot_tasks::session_anchors;
use charliebot_tasks::test_support::recovery_support::{
  BACKEND_ID, BACKEND_TYPE, FIXED_INSTRUCTIONS_BACKEND_TYPE, ROTATION_POOL_ID, Scripts, Stack,
  result_script,
};
use charliebot_web_reply::status::set_status;
use serde_json::{Value, json};

const STATUS_GOAL: &str = "ship the synthetic release";
const REVISED_GOAL: &str = "ship the revised synthetic release";
const TASK_GOAL: &str = "Deliver the synthetic release";

/// The bound every wait in this file uses. The integration runner shares its CPUs with the build and the other
/// selected tests, so a state that takes milliseconds locally can take seconds there; a wait reaches this bound only
/// when the state never arrives, and a wait that reaches it names the state it awaited.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

fn manager_task() -> TaskSpec {
  TaskSpec {
    goal: TASK_GOAL.to_string(),
    repo_path: None,
    base_branch: None,
    task_type: Some(TaskType::Implement),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  }
}

/// Hold a native id recorded under `prompt_hash` and produced by `native_backend`, as a first turn whose backend named
/// its conversation leaves it.
fn hold_native_anchor(
  stack: &Stack,
  session_id: &str,
  prompt_hash: &str,
  native_backend: &str,
) -> anyhow::Result<()> {
  let mut meta =
    stack.store().read_metadata_fresh(session_id)?.expect("the manager session is recorded");
  meta.cc_session_id = Some("native-old".to_string());
  meta.native_prompt_hash = Some(prompt_hash.to_string());
  meta.native_backend = Some(native_backend.to_string());
  meta.native_model = Some(format!("{BACKEND_ID}-model"));
  std::fs::write(
    stack.store().metadata_path(session_id),
    meta.to_json_string(&stack.features.hooks.metadata_slots(), true),
  )?;
  stack.store().invalidate_cache(session_id);
  Ok(())
}

/// The id and launch text of the turn's manager run, once the run has written it. A run in `known` is an earlier turn.
async fn wait_for_launch_text(
  stack: &Stack,
  session_id: &str,
  known: &[String],
) -> anyhow::Result<(String, String)> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    for run in stack.run_records(session_id)? {
      if known.contains(&run.id) {
        continue;
      }
      let path = stack.store().run_dir(session_id, &run.id).join(LAUNCH_TEXT_FILENAME);
      if path.is_file() {
        return Ok((run.id.clone(), std::fs::read_to_string(path)?));
      }
    }
    anyhow::ensure!(Instant::now() < deadline, "the manager turn never wrote its launch text");
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
}

/// Admit one user message, run the turn, and return the run's id and launch text once the run ends.
async fn run_turn(
  stack: &Stack,
  session_id: &str,
  text: &str,
  known: &[String],
) -> anyhow::Result<(String, String)> {
  stack.dispatch.admit_input(session_id, event_types::USER, text, "user", json!({})).await?;
  stack.dispatch.dispatch_pending(session_id).await?;
  let (run_id, prompt) = wait_for_launch_text(stack, session_id, known).await?;
  stack.wait_terminal(session_id, &run_id).await?;
  Ok((run_id, prompt))
}

/// The saved system prompt of a run: its snapshot's hash, and the text of its last block.
fn saved_prompt(stack: &Stack, session_id: &str, run_id: &str) -> anyhow::Result<Value> {
  let path = stack.store().run_dir(session_id, run_id).join(SNAPSHOT_FILENAME);
  Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

/// The two turns of a manager on `backend_type` whose own status Goal changes between them: the scripted launches,
/// the session id, the second run's id and its launch prompt.
type PackageRegistration = (&'static str, fn(&mut RuntimeHooks) -> Result<(), HookError>);

async fn turns_around_a_goal_change(
  backend_type: &str,
) -> anyhow::Result<(Stack, Scripts, String, String, String)> {
  let scripts = Scripts::new(vec![result_script("started"), result_script("continued")]);
  let web_reply: PackageRegistration = ("charliebot.web_reply", charliebot_web_reply::register);
  let stack = Stack::start_with_package(
    vec![scripts.option(BACKEND_ID, backend_type)],
    vec![BACKEND_ID.to_string()],
    web_reply,
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, Some(manager_task())).await?;
  set_status(&stack.features, &manager.id, &json!({"goal": STATUS_GOAL}).to_string())
    .await
    .expect("the manager's status Goal is stored");

  let (first_run, _) = run_turn(&stack, &manager.id, "start the work", &[]).await?;
  let first_hash = saved_prompt(&stack, &manager.id, &first_run)?["prompt_hash"]
    .as_str()
    .expect("a hash")
    .to_string();

  set_status(&stack.features, &manager.id, &json!({"goal": REVISED_GOAL}).to_string())
    .await
    .expect("the manager's status Goal is revised");
  hold_native_anchor(&stack, &manager.id, &first_hash, BACKEND_ID)?;
  let (run_id, prompt) =
    run_turn(&stack, &manager.id, "continue the work", std::slice::from_ref(&first_run)).await?;

  let saved = saved_prompt(&stack, &manager.id, &run_id)?;
  assert_ne!(saved["prompt_hash"], json!(first_hash), "the Goal change changes the prompt hash");
  let blocks = saved["blocks"].as_array().expect("the snapshot lists its blocks");
  assert_eq!(
    blocks.last().expect("the snapshot has blocks")["text"],
    format!("This session's Goal: {REVISED_GOAL}")
  );
  let meta =
    stack.store().read_metadata_fresh(&manager.id)?.expect("the manager session is recorded");
  assert_eq!(
    json!(meta.native_prompt_hash),
    saved["prompt_hash"],
    "the anchor records the launched hash"
  );
  Ok((stack, scripts, manager.id, run_id, prompt))
}

/// The measured case: a manager sets its Goal, which changes its prompt hash, and its next turn keeps the conversation.
#[tokio::test]
#[ignore = "integration"]
async fn a_changed_own_goal_continues_the_conversation_under_a_note_that_names_the_goal_block()
-> anyhow::Result<()> {
  let (stack, scripts, manager_id, _, prompt) = turns_around_a_goal_change(BACKEND_TYPE).await?;

  let note = "[Instructions changed: this session's managed instructions changed since your previous turn.\n\
              Changed or new: the Goal block.\n";
  assert!(prompt.starts_with(note), "{prompt}");
  assert!(
    prompt.ends_with("follow the current text.]\n\n[User message]\ncontinue the work"),
    "{prompt}"
  );
  assert!(!prompt.contains("Context reset"), "{prompt}");

  let builds = scripts.builds();
  assert_eq!(builds.len(), 2, "one process per turn");
  assert_eq!(
    builds[1].launch.extra_flags,
    ["--resume", "native-old"],
    "the second turn resumes the held conversation"
  );
  let instructions =
    builds[1].launch.instructions_content.as_deref().expect("the launch carries its instructions");
  assert!(
    instructions.ends_with(&format!("This session's Goal: {REVISED_GOAL}")),
    "the launch delivers the new text"
  );
  let meta =
    stack.store().read_metadata_fresh(&manager_id)?.expect("the manager session is recorded");
  assert_eq!(
    meta.cc_session_id.as_deref(),
    Some("native-old"),
    "the held conversation stays the anchor"
  );
  Ok(())
}

/// A backend whose resumed conversation keeps its first instruction text would run the turn under the old rules, so
/// its changed instructions still start a fresh conversation.
#[tokio::test]
#[ignore = "integration"]
async fn a_changed_own_goal_starts_a_fresh_conversation_on_a_backend_that_keeps_its_first_instructions()
-> anyhow::Result<()> {
  let (_stack, scripts, _, _, prompt) =
    turns_around_a_goal_change(FIXED_INSTRUCTIONS_BACKEND_TYPE).await?;

  assert!(prompt.starts_with("[Context reset: "), "{prompt}");
  let positions = [
    prompt.find("managed instructions or sources changed"),
    prompt.find("Before you respond, get oriented from your session status"),
  ];
  let positions = positions
    .map(|position| position.unwrap_or_else(|| panic!("a note line is missing from {prompt}")));
  assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{positions:?}\n{prompt}");
  assert!(
    !prompt.contains(STATUS_GOAL) && !prompt.contains(REVISED_GOAL) && !prompt.contains(TASK_GOAL),
    "the reset note names no goal: {prompt}"
  );
  let builds = scripts.builds();
  assert!(
    !builds[1].launch.extra_flags.iter().any(|flag| flag == "--resume"),
    "{:?}",
    builds[1].launch.extra_flags
  );
  Ok(())
}

/// A manager on the pool `ROTATION_POOL_ID`, whose one member is the fixture's backend, after its first turn launched.
/// Returns the stack, its scripted launches, the session id and the first turn's run id.
async fn pool_manager_after_first_turn(
  backend_type: &str,
) -> anyhow::Result<(Stack, Scripts, String, String)> {
  let scripts = Scripts::new(vec![result_script("started"), result_script("continued")]);
  let web_reply: PackageRegistration = ("charliebot.web_reply", charliebot_web_reply::register);
  let stack = Stack::start_with_package(
    vec![scripts.option(BACKEND_ID, backend_type)],
    vec![BACKEND_ID.to_string()],
    web_reply,
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack
    .node_on("manager", None, TaskProfile::Manager, Some(manager_task()), ROTATION_POOL_ID)
    .await?;
  let (first_run, _) = run_turn(&stack, &manager.id, "start the work", &[]).await?;
  Ok((stack, scripts, manager.id, first_run))
}

/// A pool session whose recorded member is no longer a pool member starts a fresh conversation. Its first input opens
/// with the handoff summary of the previous turn, which names that turn's directory.
#[tokio::test]
#[ignore = "integration"]
async fn a_pool_member_that_left_the_pool_hands_its_previous_turn_to_the_fresh_conversation()
-> anyhow::Result<()> {
  let (stack, _scripts, manager_id, first_run) =
    pool_manager_after_first_turn(BACKEND_TYPE).await?;
  hold_native_anchor(&stack, &manager_id, "held-hash", "retired-member")?;
  let (_, prompt) =
    run_turn(&stack, &manager_id, "continue the work", std::slice::from_ref(&first_run)).await?;

  let previous_dir = stack.store().run_dir(&manager_id, &first_run);
  assert!(
    prompt.contains(&previous_dir.display().to_string()),
    "the handoff names the previous turn: {prompt}"
  );
  assert!(prompt.ends_with("[User message]\ncontinue the work"), "{prompt}");
  Ok(())
}

/// A pool session whose recorded native backend is an id that is now a pool id starts a fresh conversation with the
/// handoff summary of its previous turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_native_backend_now_a_pool_id_hands_its_previous_turn_to_the_fresh_conversation()
-> anyhow::Result<()> {
  let (stack, _scripts, manager_id, first_run) =
    pool_manager_after_first_turn(BACKEND_TYPE).await?;
  hold_native_anchor(&stack, &manager_id, "held-hash", ROTATION_POOL_ID)?;
  let (_, prompt) =
    run_turn(&stack, &manager_id, "continue the work", std::slice::from_ref(&first_run)).await?;

  let previous_dir = stack.store().run_dir(&manager_id, &first_run);
  assert!(
    prompt.contains(&previous_dir.display().to_string()),
    "the handoff names the previous turn: {prompt}"
  );
  Ok(())
}

/// A user switch into the pool after the previous turn keeps the plain reset note: the fresh conversation's first input
/// opens with the note the reset reason builds, and names no previous turn.
#[tokio::test]
#[ignore = "integration"]
async fn a_user_switch_into_the_pool_keeps_the_plain_reset_note() -> anyhow::Result<()> {
  let (stack, _scripts, manager_id, first_run) =
    pool_manager_after_first_turn(BACKEND_TYPE).await?;
  stack
    .store()
    .persist_and_broadcast(
      &manager_id,
      json!({"type": event_types::BACKEND_SWITCHED, "from": "retired-member", "to": ROTATION_POOL_ID}),
    )
    .await?;
  hold_native_anchor(&stack, &manager_id, "held-hash", "retired-member")?;
  let (_, prompt) =
    run_turn(&stack, &manager_id, "continue the work", std::slice::from_ref(&first_run)).await?;

  let reason = session_anchors::backend_switch_reset_reason("retired-member", BACKEND_ID);
  let plain = session_anchors::manager_context_reset_note(&manager_id, &reason);
  assert!(prompt.starts_with(&format!("{plain}\n\n")), "{prompt}");
  let previous_dir = stack.store().run_dir(&manager_id, &first_run);
  assert!(!prompt.contains(&previous_dir.display().to_string()), "{prompt}");
  Ok(())
}

/// A user switch from an option to a pool that lists a same-conversation option first: the next turn resumes the held
/// conversation on that option.
#[tokio::test]
#[ignore = "integration"]
async fn a_user_switch_to_the_same_conversation_on_another_credential_resumes_it()
-> anyhow::Result<()> {
  const OWN: &str = "own-credential";
  const OWN_POOL: &str = "own-pool";
  let scripts = Scripts::new(vec![result_script("started"), result_script("continued")]);
  let member = |id: &str, credential: &str| {
    let mut option = scripts.option(id, BACKEND_TYPE);
    option.model = format!("{BACKEND_ID}-model");
    option.billing = Some(PoolBilling::Subscription);
    option.type_fields.insert("credential".into(), credential.into());
    option
  };
  let pool = PoolConfig {
    fallback: Vec::new(),
    id: OWN_POOL.to_string(),
    label: "Own".to_string(),
    rule: PoolRule::Priority,
    members: vec![PoolMember { backend: OWN.to_string() }],
    visible: true,
  };
  let stack = Stack::start_with_auto(
    vec![member(BACKEND_ID, "synthetic-key-a"), member(OWN, "synthetic-key-b")],
    vec![BACKEND_ID.to_string()],
    pool,
  )
  .await?;
  stack.write_access_key()?;
  let manager = stack.node("manager", None, TaskProfile::Manager, Some(manager_task())).await?;
  let (first_run, _) = run_turn(&stack, &manager.id, "start the work", &[]).await?;
  let first_hash = saved_prompt(&stack, &manager.id, &first_run)?["prompt_hash"]
    .as_str()
    .expect("a hash")
    .to_string();
  hold_native_anchor(&stack, &manager.id, &first_hash, BACKEND_ID)?;
  stack.store().switch_backend(&manager.id, OWN_POOL).await?;
  stack
    .store()
    .persist_and_broadcast(
      &manager.id,
      json!({"type": event_types::BACKEND_SWITCHED, "from": BACKEND_ID, "to": OWN_POOL}),
    )
    .await?;

  let (run_id, prompt) =
    run_turn(&stack, &manager.id, "continue the work", std::slice::from_ref(&first_run)).await?;

  assert!(!prompt.contains("Context reset") && !prompt.contains("Handoff summary"), "{prompt}");
  let builds = scripts.builds();
  assert_eq!(builds[1].launch.extra_flags, ["--resume", "native-old"]);
  let run = stack.run_records(&manager.id)?.into_iter().find(|run| run.id == run_id);
  assert_eq!(run.expect("the turn's run").backend.as_deref(), Some(OWN));
  let meta = stack.store().read_metadata_fresh(&manager.id)?.expect("the manager is recorded");
  assert_eq!(meta.native_backend.as_deref(), Some(OWN));
  assert_eq!(meta.cc_session_id.as_deref(), Some("native-old"));
  Ok(())
}

const LEDGER_SKILL: &str = "lantern-ledger";

/// A global skill that a turn names joins that turn's launch prompt, and the turn's saved snapshot is the one an
/// unmatched turn saved: the on-demand context never enters the system prompt or its hash.
#[tokio::test]
#[ignore = "integration"]
async fn a_matched_skill_joins_the_launch_prompt_and_leaves_the_snapshot_unchanged()
-> anyhow::Result<()> {
  let scripts = Scripts::new(vec![result_script("started"), result_script("continued")]);
  let web_reply: PackageRegistration = ("charliebot.web_reply", charliebot_web_reply::register);
  let stack = Stack::start_with_package(
    vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
    vec![BACKEND_ID.to_string()],
    web_reply,
  )
  .await?;
  stack.write_access_key()?;
  let skill_dir = stack.cfg.charliebot_home.join("skills").join(LEDGER_SKILL);
  fs::create_dir_all(&skill_dir)?;
  fs::write(
    skill_dir.join("SKILL.md"),
    format!(
      "---\nname: {LEDGER_SKILL}\ndescription: Keeps the synthetic entries dated\n---\n\nRecord each entry the day it lands.\n"
    ),
  )?;
  let manager = stack.node("manager", None, TaskProfile::Manager, Some(manager_task())).await?;

  let (first_run, first_prompt) = run_turn(&stack, &manager.id, "start the work", &[]).await?;
  assert!(!first_prompt.contains(LEDGER_SKILL), "{first_prompt}");
  let (second_run, second_prompt) = run_turn(
    &stack,
    &manager.id,
    "continue with lantern-ledger now",
    std::slice::from_ref(&first_run),
  )
  .await?;
  assert!(second_prompt.contains("<!-- on-demand-context:"), "{second_prompt}");
  assert!(second_prompt.contains("Record each entry the day it lands."), "{second_prompt}");

  let first = saved_prompt(&stack, &manager.id, &first_run)?;
  let second = saved_prompt(&stack, &manager.id, &second_run)?;
  assert_eq!(
    second["prompt_hash"], first["prompt_hash"],
    "the matched skill leaves the prompt hash unchanged"
  );
  assert_eq!(
    second["blocks"], first["blocks"],
    "the matched skill leaves every snapshot block unchanged"
  );
  Ok(())
}
