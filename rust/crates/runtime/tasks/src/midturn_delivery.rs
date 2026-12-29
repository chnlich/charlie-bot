//! The dispatcher half of live user-message delivery for manager turns and worker work runs.
//!
//! The delivery state lives in the runtime (`charliebot_services::midturn_delivery`), and each backend writes into it
//! through its codec. This module offers the pending inputs to the live Run, records the acknowledgements on the
//! manager item, and claims the inputs the Run delivered, as its persisted `input_delivered` events name them, at the
//! finish. It also binds a launched or reattached process to its Run, so the dispatcher can reach it.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use charliebot_agents::backend_types::{self, BuiltBackend};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::spawn::open_fifo_writer;
use charliebot_agents::transport::turn_weight;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::text_repr::field_text;
use charliebot_services::backend::{AgentBackend, LaunchArgs};
use charliebot_services::hooks::FeatureContext;
use charliebot_services::midturn_delivery::{
  DeliveryState, bind_process, is_gated_run, offer as offer_write,
};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::{MIDTURN_INPUT_FIFO_NAME, RunKind, RunRecord};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::task_input_prompt::compose_input_prompt;
use crate::turn_merge;

/// True for a manager session (`charliebot_services::midturn_delivery::is_manager_session`).
pub use charliebot_services::midturn_delivery::is_manager_session;

/// One fresh whole-file translator: the mutable event projection of one raw-log scan.
pub type FreshTranslate = Box<dyn FnMut(Value) -> anyhow::Result<Vec<Value>> + Send>;

/// The launch arguments that give a Run's backend its live-input state, from its backend type's lifecycle
/// (`midturn_launch_kwargs`). An empty map for a type no package registered: it has no live-input path, and the build
/// reports the type.
pub fn live_input_kwargs(
  features: &FeatureContext,
  backend_type: &str,
  meta: &SessionMetadata,
  run_kind: RunKind,
  run_id: &str,
) -> anyhow::Result<Map<String, Value>> {
  match features.hooks.lifecycle_for(backend_type) {
    Ok(lifecycle) => lifecycle.midturn_launch_kwargs(meta, run_kind, Some(run_id)),
    Err(_) => Ok(Map::new()),
  }
}

/// Binds a launched process's live-input state under its Run id, so the dispatcher can offer it inputs. A backend
/// launched without a Run id takes no offers, so its process stays unbound.
pub fn bind_launched(backend: &dyn AgentBackend) {
  if backend.midturn_run_id().is_none() {
    return;
  }
  if let Some(state) = backend.midturn_state() {
    bind_process(state);
  }
}

/// Reattaches the live input pipe that a server restart left open, while the Run's process still runs, and binds the
/// process that has a Run id. A Run with no Run id takes no offers, and its pipe serves the writes its codec owes. A turn
/// that already ended, a backend without an input pipe, or a process that has
/// exited keeps its input for the next run. `midturn_run_id` is the id the backend names for the Run. `delivered` holds
/// the input ids the session chat records as delivered to this Run (`delivered_input_ids`); the writes it does not
/// hold still await their delivery.
pub async fn reattach_resumed(
  state: &Arc<DeliveryState>,
  input_fifo: bool,
  midturn_run_id: Option<&str>,
  delivered: &HashSet<String>,
  log_dir: &Path,
  is_alive: &Arc<dyn Fn() -> bool + Send + Sync>,
) -> anyhow::Result<()> {
  if !(is_alive() && state.turn_status().is_none() && input_fifo) {
    return Ok(());
  }
  state.restore_delivered(delivered)?;
  let fifo_path = log_dir.join(MIDTURN_INPUT_FIFO_NAME);
  match open_fifo_writer(&fifo_path) {
    Ok(writer) => {
      let alive_probe = Arc::clone(is_alive);
      state.reattach_stdin(Box::new(writer), Arc::new(move || !alive_probe())).await?;
      if midturn_run_id.is_some() {
        bind_process(Arc::clone(state));
      }
      Ok(())
    }
    Err(error) if !is_alive() => {
      tracing::debug!(target: "charliebot_tasks", ?midturn_run_id, error = %error, "resume_fifo_exited");
      Ok(())
    }
    Err(error) => {
      Err(error).with_context(|| format!("reopening mid-turn input pipe {}", fifo_path.display()))
    }
  }
}

/// Write each eligible pending user event once to the live Run (`midturn_delivery.offer`).
pub async fn offer(
  features: &FeatureContext,
  meta: &SessionMetadata,
  run: &RunRecord,
  pending: &[ChatEvent],
) -> anyhow::Result<Vec<String>> {
  if !is_gated_run(meta, run.kind) {
    return Ok(Vec::new());
  }
  let mut inputs = Vec::new();
  for event in pending {
    if !turn_merge::joins_running_turn(event) {
      continue;
    }
    let (content, _uploads) =
      compose_input_prompt(features, meta, std::slice::from_ref(event), &Map::new())?;
    let id =
      event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string);
    inputs.push((id, content));
  }
  let mut on_demand_marker = None;
  if !inputs.is_empty() {
    let turn_text =
      inputs.iter().map(|(_, content)| content.as_str()).collect::<Vec<_>>().join("\n");
    let block = crate::on_demand_context::select_for_turn(features, meta, &turn_text, false)?;
    if let Some(last) = inputs.last_mut().filter(|_| !block.text.is_empty()) {
      last.1.push_str("\n\n");
      last.1.push_str(&block.text);
      on_demand_marker = Some((last.0.clone(), block.marker));
    }
  }
  let offered = offer_write(&run.id, inputs).await?;
  let user_joined = pending.iter().any(|event| {
    event
      .get("id")
      .and_then(CompactValue::as_str)
      .is_some_and(|id| offered.iter().any(|sent| sent == id))
      && event_types::operator_message_text(event).is_some()
  });
  if meta.profile == TaskProfile::Manager && user_joined {
    let config = SessionCgroupConfig::from_config(&*features.config.get()?);
    turn_weight::raise(&config, &meta.id);
  }
  if let Some((_, marker)) = on_demand_marker.filter(|(id, _)| offered.contains(id)) {
    crate::on_demand_context::record_midturn_delivery(&features.store, &meta.id, &run.id, &marker)?;
  }
  Ok(offered)
}

/// Add one replayed user id to the live manager item's input batch (`midturn_delivery.record_ack`).
///
/// The item's batch becomes the turn's `master_done` input ids, while the run record holds the receipts that the
/// web-reply readers consult.
pub fn record_ack(
  user_event_ids: &mut Vec<String>,
  item_run_id: &str,
  event: &Value,
) -> anyhow::Result<()> {
  if event.get("type").and_then(Value::as_str) != Some(event_types::INPUT_DELIVERED) {
    return Ok(());
  }
  let run_id = field_text(event.get(event_types::RUN_ID));
  if run_id != item_run_id {
    anyhow::bail!("input delivery for Run {run_id} reached manager Run {item_run_id}");
  }
  let input_id = field_text(event.get(event_types::INPUT_EVENT_ID));
  if !user_event_ids.contains(&input_id) {
    user_event_ids.push(input_id);
  }
  Ok(())
}

/// The dispatcher operation that binds delivered inputs to a Run.
pub trait ClaimEchoedInputs: Send + Sync {
  /// Append the still-pending USER events that the launched Run echoed. The caller decides which Runs take input
  /// (`claim_finish_inputs`).
  fn claim_echoed_user_inputs<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    echoed_ids: &'a HashSet<String>,
  ) -> BoxFuture<'a, anyhow::Result<Vec<String>>>;
}

/// The input ids mid-turn delivery handed one Run, read from the Run's persisted `input_delivered` events. The finish
/// claim and the close check both read them, so a delivery counts once the runtime has recorded it.
pub fn delivered_input_ids<'a>(
  facts: impl IntoIterator<Item = &'a ChatEvent>,
  run_id: &str,
) -> HashSet<String> {
  facts
    .into_iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::INPUT_DELIVERED)
    })
    .filter(|event| event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run_id))
    .filter_map(|event| {
      event.get(event_types::INPUT_EVENT_ID).and_then(CompactValue::as_str).map(str::to_string)
    })
    .collect()
}

/// Claim only pending user events whose ids the successful Run delivered (`claim_finish_inputs`). A Run that takes no
/// live input claims nothing.
pub async fn claim_finish_inputs(
  dispatcher: &dyn ClaimEchoedInputs,
  meta: &SessionMetadata,
  run_id: &str,
  run_kind: RunKind,
  delivered: HashSet<String>,
  successful: bool,
) -> anyhow::Result<Vec<String>> {
  if !is_gated_run(meta, run_kind) || !successful || delivered.is_empty() {
    return Ok(Vec::new());
  }
  dispatcher.claim_echoed_user_inputs(&meta.id, run_id, &delivered).await
}

/// Resumes `backend`'s live-input state from `log_dir` when present and returns its translator.
pub fn translator_from_backend(
  backend: &dyn AgentBackend,
  log_dir: Option<&Path>,
) -> anyhow::Result<FreshTranslate> {
  if let (Some(state), Some(dir)) = (backend.midturn_state(), log_dir) {
    state.set_run_dir(dir)?;
    state.resume(dir, 0)?;
  }
  let mut translator = backend.translator();
  Ok(Box::new(move |event| translator.translate(event)))
}

/// Builds and resumes a Run's backend for post-restart follow, returning `None` when the backend cannot be constructed.
pub fn build_resumed_backend(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  meta: &SessionMetadata,
  run_kind: RunKind,
  run_id: &str,
  log_dir: &Path,
) -> anyhow::Result<Option<BuiltBackend>> {
  let backend_kwargs = live_input_kwargs(features, &option.backend_type, meta, run_kind, run_id)?;
  let launch =
    LaunchArgs { backend_kwargs, log_dir: Some(log_dir.to_path_buf()), ..LaunchArgs::default() };
  match backend_types::build_backend(Arc::clone(&features.hooks), option, cfg, launch) {
    Ok(built) => {
      if let Some(state) = built.backend.midturn_state() {
        state.set_run_dir(log_dir)?;
        state.resume(log_dir, 0)?;
      }
      Ok(Some(built))
    }
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "master_cc_resume_translate_unresolved");
      Ok(None)
    }
  }
}

/// Build the fresh raw-log translator used to follow or reconcile one Run (`midturn_delivery.fresh_translate`).
///
/// Stateful translates require one instance per scan. A gated Run's replay lines need the gated backend's translator, so
/// the launch carries the mid-turn kwargs its lifecycle returns. A build failure passes each raw event through
/// unchanged, the same way the worker side's reconcile translate does — never a crash of the follow.
pub fn fresh_translate(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  option: Option<&BackendOption>,
  meta: &SessionMetadata,
  run_kind: RunKind,
  run_id: &str,
  log_dir: Option<&Path>,
) -> anyhow::Result<FreshTranslate> {
  let Some(option) = option else {
    return Ok(Box::new(|event| Ok(vec![event])));
  };
  let backend_kwargs = live_input_kwargs(features, &option.backend_type, meta, run_kind, run_id)?;
  let launch =
    LaunchArgs { backend_kwargs, log_dir: log_dir.map(Path::to_path_buf), ..LaunchArgs::default() };
  match backend_types::build_backend(Arc::clone(&features.hooks), option, cfg, launch) {
    Ok(built) => translator_from_backend(built.backend.as_ref(), log_dir),
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", backend = %option.id, error = %error, "master_cc_resume_translate_unresolved");
      Ok(Box::new(|event| Ok(vec![event])))
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use charliebot_agents::backend_types;
  use charliebot_core::utc_datetime::UtcDateTime;
  use charliebot_services::backend::LaunchArgs;
  use charliebot_services::midturn_delivery as claude_midturn;
  use charliebot_store::run_records::{RunKind, run_record_text};
  use serde_json::json;
  use tokio::io::AsyncWrite;

  use crate::test_fixtures;
  use charliebot_store::run_records::SNAPSHOT_FILENAME;

  use super::*;

  struct RecordingStdin(Arc<Mutex<Vec<u8>>>);

  impl AsyncWrite for RecordingStdin {
    fn poll_write(
      self: std::pin::Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
      buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
      self.0.lock().expect("recording stdin mutex is not poisoned").extend_from_slice(buf);
      std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
      self: std::pin::Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
      std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
      self: std::pin::Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
      std::task::Poll::Ready(Ok(()))
    }
  }

  #[tokio::test]
  async fn midturn_offer_appends_a_matched_skill_to_the_input_and_leaves_the_run_snapshot_unchanged()
   {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        charliebot_web_reply::register(hooks)
      },
    );
    let skill_dir = checkout.join("skills").join("lantern-ledger");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
      skill_dir.join("SKILL.md"),
      "---\nname: lantern-ledger\ndescription: Keeps the synthetic entries dated\n---\n\nRecord each entry the day it lands.\n",
    )
    .unwrap();
    let cfg = features.config.get().unwrap();
    let option = cfg.get_backend_option("fable").unwrap().clone();
    let run_id = "11111111-2222-3333-4444-555555555553";
    let message_id = "22222222-2222-3333-4444-555555555553";
    let backend = {
      let launch = LaunchArgs {
        backend_kwargs: serde_json::Map::from_iter([
          ("run_kind".to_string(), json!("work")),
          ("midturn_delivery".to_string(), json!(true)),
          ("midturn_run_id".to_string(), json!(run_id)),
        ]),
        ..LaunchArgs::default()
      };
      backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch)
        .unwrap()
        .backend
    };
    let meta = test_fixtures::manager_session(
      &features,
      "midturn-skill",
      "fable",
      None,
      "claude-midturn-skill",
    )
    .await;
    let run = test_fixtures::run_record(&meta.id, run_id, RunKind::ManagerTurn);
    let user_event = ChatEvent::from(
      json!({"id": message_id, "type": event_types::USER, "content": "Please update the lantern-ledger entry."}),
    );
    let run_dir = features.store.run_dir(&meta.id, run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join(SNAPSHOT_FILENAME), "sentinel").unwrap();
    let recorded = Arc::new(Mutex::new(Vec::<u8>::new()));
    let state = backend.midturn_state().expect("a gated Claude run has delivery state");
    std::fs::create_dir_all(home.path().join("run")).unwrap();
    state.set_run_dir(&home.path().join("run")).unwrap();
    state
      .write_prompt(
        Box::new(RecordingStdin(Arc::clone(&recorded))),
        Arc::new(|| false),
        "Initial prompt",
      )
      .await
      .unwrap();
    claude_midturn::bind_process(Arc::clone(&state));

    let written = offer(&features, &meta, &run, &[user_event]).await.unwrap();
    assert_eq!(written, [message_id.to_string()]);
    assert_eq!(std::fs::read_to_string(run_dir.join(SNAPSHOT_FILENAME)).unwrap(), "sentinel");
    let lines = recorded.lock().expect("recording stdin mutex is not poisoned").clone();
    let lines = String::from_utf8(lines).unwrap();
    let lines =
      lines.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>();
    let content = lines[1]["message"]["content"].as_str().expect("the delivered input is text");
    assert!(
      content.starts_with("[User message]\nPlease update the lantern-ledger entry."),
      "{content}"
    );
    assert!(content.contains("<!-- on-demand-context:"), "{content}");
    assert!(content.contains("Record each entry the day it lands."), "{content}");
  }

  #[tokio::test]
  async fn midturn_offer_writes_manager_user_messages_and_stops_at_result() {
    charliebot_services::thread_origin::register_origin_field("slack", "slack_origin");
    charliebot_services::thread_origin::register_origin_field("discord", "discord_origin");
    charliebot_services::thread_origin::register_origin_field("feishu", "feishu_origin");
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        charliebot_web_reply::register(hooks)
      },
    );
    let cfg = features.config.get().unwrap();
    let option = cfg.get_backend_option("fable").unwrap().clone();
    let run_id = "11111111-2222-3333-4444-555555555552";
    let message_id = "22222222-2222-3333-4444-555555555552";
    let backend = {
      let launch = LaunchArgs {
        backend_kwargs: serde_json::Map::from_iter([
          ("run_kind".to_string(), json!("work")),
          ("midturn_delivery".to_string(), json!(true)),
          ("midturn_run_id".to_string(), json!(run_id)),
        ]),
        ..LaunchArgs::default()
      };
      backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch)
        .unwrap()
        .backend
    };
    let meta =
      test_fixtures::manager_session(&features, "midturn-offer", "fable", None, "claude-midturn")
        .await;
    let run = test_fixtures::run_record(&meta.id, run_id, RunKind::ManagerTurn);
    let user_event = ChatEvent::from(
      json!({"id": message_id, "type": event_types::USER, "content": "Please change the answer."}),
    );
    let agent_event = ChatEvent::from(
      json!({"id": "agent-1", "type": event_types::AGENT_MESSAGE, "content": "Keep this queued."}),
    );
    let recorded = Arc::new(Mutex::new(Vec::<u8>::new()));
    let state = backend.midturn_state().expect("a gated Claude run has delivery state");
    std::fs::create_dir_all(home.path().join("run")).unwrap();
    state.set_run_dir(&home.path().join("run")).unwrap();
    state
      .write_prompt(
        Box::new(RecordingStdin(Arc::clone(&recorded))),
        Arc::new(|| false),
        "Initial prompt",
      )
      .await
      .unwrap();
    claude_midturn::bind_process(Arc::clone(&state));

    let written = offer(&features, &meta, &run, &[user_event, agent_event]).await.unwrap();
    assert_eq!(written, [message_id.to_string()]);
    let lines = recorded.lock().expect("recording stdin mutex is not poisoned").clone();
    let lines = String::from_utf8(lines).unwrap();
    let lines =
      lines.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>();
    assert_eq!(
      lines.iter().map(|line| line["uuid"].clone()).collect::<Vec<_>>(),
      [json!(run_id), json!(message_id)]
    );
    assert_eq!(lines[0]["message"]["content"], json!("Initial prompt"));
    assert_eq!(lines[1]["message"]["content"], json!("[User message]\nPlease change the answer."));

    // A manager bound to a chat thread takes live input as a web manager does, each platform's thread alike.
    let thread_metas = [
      (
        "thread",
        "slack_origin",
        json!({"team_id":"T","channel_id":"C","thread_ts":"1.0"}),
        "33333333-2222-3333-4444-555555555552",
      ),
      (
        "discord-thread",
        "discord_origin",
        json!({"guild_id":"G","parent_channel_id":"C","thread_id":"1"}),
        "33333333-2222-3333-4444-555555555553",
      ),
      (
        "feishu-thread",
        "feishu_origin",
        json!({"tenant_key":"T","chat_id":"oc_synthetic","root_id":"om_synthetic"}),
        "33333333-2222-3333-4444-555555555554",
      ),
    ];
    // The initial prompt, the web message and one message per thread manager are each one stdin line.
    let written_lines = 2 + thread_metas.len();
    for (session_id, origin_field, origin, thread_message_id) in thread_metas {
      let mut thread_meta = test_fixtures::manager_session(
        &features,
        session_id,
        "fable",
        None,
        &format!("claude-{session_id}"),
      )
      .await;
      thread_meta.extra.insert(origin_field.to_string(), origin);
      assert_eq!(
        offer(&features, &thread_meta, &run, &[user_event_ref(thread_message_id)]).await.unwrap(),
        [thread_message_id.to_string()],
        "{origin_field}"
      );
    }
    let worker_run = test_fixtures::run_record(&meta.id, run_id, RunKind::Work);
    assert_eq!(
      offer(&features, &meta, &worker_run, &[user_event_ref(message_id)]).await.unwrap(),
      Vec::<String>::new()
    );

    state.observe(&json!({"type": "result"})).unwrap();
    state.settle_turn().await.unwrap();
    let late = ChatEvent::from(
      json!({"id": "late-after-result", "type": event_types::USER, "content": "Too late."}),
    );
    assert_eq!(offer(&features, &meta, &run, &[late]).await.unwrap(), Vec::<String>::new());
    assert_eq!(
      recorded
        .lock()
        .expect("recording stdin mutex is not poisoned")
        .iter()
        .filter(|byte| **byte == b'\n')
        .count(),
      written_lines,
      "the late message stays queued"
    );
    claude_midturn::release_run(run_id);
  }

  /// A stdin whose every write fails, as a pipe does once its reader has gone.
  struct BrokenStdin;

  impl AsyncWrite for BrokenStdin {
    fn poll_write(
      self: std::pin::Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
      _buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
      std::task::Poll::Ready(Err(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "synthetic broken pipe",
      )))
    }

    fn poll_flush(
      self: std::pin::Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
      std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
      self: std::pin::Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
      std::task::Poll::Ready(Ok(()))
    }
  }

  /// A worker that a synthetic manager dispatched, whose Claude run the tests bind.
  async fn worker_session(features: &FeatureContext, request_id: &str) -> SessionMetadata {
    let parent_request = format!("{request_id}-parent");
    let parent = test_fixtures::manager_session(
      features,
      &parent_request,
      "fable",
      None,
      &format!("claude-{parent_request}"),
    )
    .await;
    test_fixtures::dispatched_worker_session(
      features,
      &parent.id,
      request_id,
      request_id,
      "/synthetic/worker-checkout",
    )
    .await
  }

  fn worker_features(checkout: &Path) -> Arc<FeatureContext> {
    test_fixtures::features_with(checkout, checkout, &test_fixtures::claude_config(None), |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
    })
  }

  /// A worker's work run takes a user message while it runs, and an agent message or a review run takes none. A run
  /// that ended takes nothing, so its message waits for the next run.
  #[tokio::test]
  async fn a_worker_work_run_takes_a_user_message_while_it_runs() {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = worker_features(&checkout);
    let worker = worker_session(&features, "worker-midturn").await;
    let run_id = "11111111-2222-3333-4444-555555555561";
    let (recorded, state) = bind_gated_run(&features, home.path(), run_id).await;
    let work = test_fixtures::run_record(&worker.id, run_id, RunKind::Work);
    let review = test_fixtures::run_record(&worker.id, run_id, RunKind::Review);
    let agent_event = ChatEvent::from(
      json!({"id": "w-agent", "type": event_types::AGENT_MESSAGE, "content": "Agent note."}),
    );

    let written = offer(
      &features,
      &worker,
      &work,
      &[user_message("w-user", "Use the new label."), agent_event],
    )
    .await
    .unwrap();
    assert_eq!(written, ["w-user"]);
    // The web-reply preamble labels manager messages only; a worker's message is its bare text, as its queued input is.
    assert_eq!(received_texts(&recorded), ["Use the new label."]);
    assert_eq!(
      offer(&features, &worker, &review, &[user_message("w-review", "Not for review.")])
        .await
        .unwrap(),
      Vec::<String>::new()
    );

    state.observe(&json!({"type": "result"})).unwrap();
    state.settle_turn().await.unwrap();
    assert_eq!(
      offer(&features, &worker, &work, &[user_message("w-late", "After the turn.")]).await.unwrap(),
      Vec::<String>::new(),
      "a message after the turn ended waits for the next run"
    );
    claude_midturn::release_run(run_id);
    assert_eq!(
      offer(&features, &worker, &work, &[user_message("w-ended", "After the run.")]).await.unwrap(),
      Vec::<String>::new(),
      "a released run takes nothing"
    );
  }

  /// A restarted worker run restores its input ledger from its input log, so a message it already took is not written
  /// again, and a message that arrives after the restart is written once.
  #[tokio::test]
  async fn a_restarted_worker_run_does_not_write_a_message_twice() {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = worker_features(&checkout);
    let cfg = features.config.get().unwrap();
    let option = cfg.get_backend_option("fable").unwrap().clone();
    let worker = worker_session(&features, "worker-restart").await;
    let run_id = "11111111-2222-3333-4444-555555555562";
    let (_recorded, _state) = bind_gated_run(&features, home.path(), run_id).await;
    let work = test_fixtures::run_record(&worker.id, run_id, RunKind::Work);
    assert_eq!(
      offer(&features, &worker, &work, &[user_message("w-1", "First.")]).await.unwrap(),
      ["w-1"]
    );
    claude_midturn::release_run(run_id);

    // The restarted server builds the run's backend from the same live-input launch and reattaches its input pipe.
    let log_dir = home.path().join("run");
    let resumed =
      build_resumed_backend(&features, &cfg, &option, &worker, RunKind::Work, run_id, &log_dir)
        .unwrap()
        .expect("the Claude backend builds");
    let state = resumed.backend.midturn_state().expect("a gated Claude run has delivery state");
    let recorded = Arc::new(Mutex::new(Vec::<u8>::new()));
    state
      .reattach_stdin(Box::new(RecordingStdin(Arc::clone(&recorded))), Arc::new(|| false))
      .await
      .unwrap();
    claude_midturn::bind_process(Arc::clone(&state));

    let written = offer(
      &features,
      &worker,
      &work,
      &[user_message("w-1", "First."), user_message("w-2", "Second.")],
    )
    .await
    .unwrap();
    assert_eq!(written, ["w-2"]);
    let bytes = recorded.lock().expect("recording stdin mutex is not poisoned").clone();
    let lines = String::from_utf8(bytes).unwrap();
    assert_eq!(lines.lines().count(), 1, "{lines}");
    assert!(lines.contains(r#""content":"Second.""#), "{lines}");
    claude_midturn::release_run(run_id);
  }

  /// A write that fails is an error, and the message is not reported as delivered: the echo of a delivery is the only
  /// record of one.
  #[tokio::test]
  async fn a_failed_write_is_an_error_and_no_delivery_is_recorded() {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = worker_features(&checkout);
    let cfg = features.config.get().unwrap();
    let option = cfg.get_backend_option("fable").unwrap().clone();
    let worker = worker_session(&features, "worker-failed-write").await;
    let run_id = "11111111-2222-3333-4444-555555555563";
    let log_dir = home.path().join("run");
    std::fs::create_dir_all(&log_dir).unwrap();
    let built =
      build_resumed_backend(&features, &cfg, &option, &worker, RunKind::Work, run_id, &log_dir)
        .unwrap()
        .expect("the Claude backend builds");
    let state = built.backend.midturn_state().expect("a gated Claude run has delivery state");
    state.reattach_stdin(Box::new(BrokenStdin), Arc::new(|| false)).await.unwrap();
    claude_midturn::bind_process(Arc::clone(&state));
    let work = test_fixtures::run_record(&worker.id, run_id, RunKind::Work);

    assert!(offer(&features, &worker, &work, &[user_message("w-1", "Lost pipe.")]).await.is_err());
    claude_midturn::release_run(run_id);
  }

  /// A skill of the synthetic checkout, with its description and body.
  fn write_skill(checkout: &Path, name: &str, description: &str, body: &str) {
    let dir = checkout.join("skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
      dir.join("SKILL.md"),
      format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
    )
    .unwrap();
  }

  fn user_message(message_id: &str, content: &str) -> ChatEvent {
    ChatEvent::from(json!({"id": message_id, "type": event_types::USER, "content": content}))
  }

  /// The run `run_id` of `session_id`, launched and claimed and stored, with the launch prompt that its turn start wrote.
  fn claimed_run(features: &FeatureContext, session_id: &str, run_id: &str) -> RunRecord {
    let mut run = test_fixtures::run_record(session_id, run_id, RunKind::ManagerTurn);
    run.started_at = Some(UtcDateTime::now());
    run.claimed_at = Some(UtcDateTime::now());
    let run_dir = features.store.run_dir(session_id, run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
      run_dir.join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME),
      "Initial launch text\n",
    )
    .unwrap();
    std::fs::write(features.store.run_metadata_path(session_id, run_id), run_record_text(&run))
      .unwrap();
    run
  }

  /// Bind a gated Claude run `run_id` to a recording stdin after its initial prompt. Returns the recording and the run's
  /// delivery state.
  async fn bind_gated_run(
    features: &FeatureContext,
    home: &Path,
    run_id: &str,
  ) -> (Arc<Mutex<Vec<u8>>>, Arc<claude_midturn::DeliveryState>) {
    let cfg = features.config.get().unwrap();
    let option = cfg.get_backend_option("fable").unwrap().clone();
    let launch = LaunchArgs {
      backend_kwargs: serde_json::Map::from_iter([
        ("run_kind".to_string(), json!("work")),
        ("midturn_delivery".to_string(), json!(true)),
        ("midturn_run_id".to_string(), json!(run_id)),
      ]),
      ..LaunchArgs::default()
    };
    let backend = backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch)
      .unwrap()
      .backend;
    let recorded = Arc::new(Mutex::new(Vec::<u8>::new()));
    let state = backend.midturn_state().expect("a gated Claude run has delivery state");
    std::fs::create_dir_all(home.join("run")).unwrap();
    state.set_run_dir(&home.join("run")).unwrap();
    state
      .write_prompt(
        Box::new(RecordingStdin(Arc::clone(&recorded))),
        Arc::new(|| false),
        "Initial prompt",
      )
      .await
      .unwrap();
    claude_midturn::bind_process(Arc::clone(&state));
    (recorded, state)
  }

  /// The text of each user line that the run received after its initial prompt.
  fn received_texts(recorded: &Mutex<Vec<u8>>) -> Vec<String> {
    let bytes = recorded.lock().expect("recording stdin mutex is not poisoned").clone();
    String::from_utf8(bytes)
      .unwrap()
      .lines()
      .skip(1)
      .map(|line| {
        let value: Value = serde_json::from_str(line).unwrap();
        value["message"]["content"].as_str().expect("the delivered input is text").to_string()
      })
      .collect()
  }

  #[tokio::test]
  async fn a_midturn_delivery_matched_by_a_child_is_recorded_once_and_never_repeated_or_unread() {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        charliebot_web_reply::register(hooks)
      },
    );
    write_skill(
      &checkout,
      "lantern-ledger",
      "Keeps the synthetic entries dated",
      "Record each entry the day it lands.",
    );
    let parent = test_fixtures::manager_session(
      &features,
      "midturn-record",
      "fable",
      None,
      "claude-midturn-record",
    )
    .await;
    // Only the dispatched child names the skill, so the follow-up's own text does not match it.
    test_fixtures::dispatched_worker_session(
      &features,
      &parent.id,
      "midturn-record-child",
      "lantern-ledger",
      "/synthetic/worker-checkout",
    )
    .await;
    let run_id = "11111111-2222-3333-4444-555555555554";
    let run = claimed_run(&features, &parent.id, run_id);
    let (recorded, _state) = bind_gated_run(&features, home.path(), run_id).await;
    let launch_path = features
      .store
      .run_dir(&parent.id, run_id)
      .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME);

    let first =
      offer(&features, &parent, &run, &[user_message("first", "Please update the entry.")])
        .await
        .unwrap();
    assert_eq!(first, ["first"]);
    assert!(received_texts(&recorded)[0].contains("Record each entry the day it lands."));
    let launch = std::fs::read_to_string(&launch_path).unwrap();
    assert_eq!(
      launch,
      "Initial launch text\n\n<!-- on-demand-context: skill:lantern-ledger=full -->\n"
    );

    // A second follow-up: the skill is already in full, so neither its body nor its marker repeats.
    let second = offer(&features, &parent, &run, &[user_message("second", "Please keep going.")])
      .await
      .unwrap();
    assert_eq!(second, ["second"]);
    assert!(!received_texts(&recorded)[1].contains("Record each entry"));
    assert_eq!(std::fs::read_to_string(&launch_path).unwrap(), launch);

    // The next turn start does not deliver the skill again.
    let next =
      crate::on_demand_context::select_for_turn(&features, &parent, "Next turn text.", false)
        .unwrap();
    assert!(!next.text.contains("skill:lantern-ledger"), "{}", next.text);
  }

  /// A run that ended before the session's Claude session started keeps its markers out of the session's window, even when
  /// a mid-turn follow-up moved the run's claim time into the window.
  #[tokio::test]
  async fn a_run_launched_before_the_window_does_not_carry_its_markers_into_it() {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        charliebot_web_reply::register(hooks)
      },
    );
    write_skill(
      &checkout,
      "lantern-ledger",
      "Keeps the synthetic entries dated",
      "Record each entry the day it lands.",
    );
    let session = test_fixtures::manager_session(
      &features,
      "midturn-window",
      "fable",
      None,
      "claude-midturn-window",
    )
    .await;
    let run_id = "11111111-2222-3333-4444-555555555556";
    let mut run = test_fixtures::run_record(&session.id, run_id, RunKind::ManagerTurn);
    run.started_at = Some(UtcDateTime::parse("2000-01-01T00:00:00Z").unwrap());
    run.ended_at = Some(UtcDateTime::parse("2000-01-01T00:00:05Z").unwrap());
    run.claimed_at = Some(UtcDateTime::now());
    let run_dir = features.store.run_dir(&session.id, run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
      run_dir.join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME),
      "Initial launch text\n\n<!-- on-demand-context: skill:lantern-ledger=full -->\n",
    )
    .unwrap();
    std::fs::write(features.store.run_metadata_path(&session.id, run_id), run_record_text(&run))
      .unwrap();

    let next = crate::on_demand_context::select_for_turn(
      &features,
      &session,
      "Please use lantern-ledger for this turn.",
      false,
    )
    .unwrap();
    assert!(next.text.contains("Record each entry the day it lands."), "{}", next.text);
  }

  /// Write the manager run `run_id` of `session_id`, started at 2000-01-01 and ended at `ended` (`None` while it still
  /// runs), with the launch prompt `launch` and the native session `native_session_id` it recorded, if any.
  fn write_turn_run(
    features: &FeatureContext,
    session_id: &str,
    run_id: &str,
    ended: Option<&str>,
    launch: &str,
    native_session_id: Option<&str>,
  ) {
    let mut run = test_fixtures::run_record(session_id, run_id, RunKind::ManagerTurn);
    run.started_at = Some(UtcDateTime::parse("2000-01-01T00:00:00Z").unwrap());
    run.ended_at = ended.map(|time| UtcDateTime::parse(time).unwrap());
    run.native_session_id = native_session_id.map(str::to_string);
    let run_dir = features.store.run_dir(session_id, run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME), launch)
      .unwrap();
    std::fs::write(features.store.run_metadata_path(session_id, run_id), run_record_text(&run))
      .unwrap();
  }

  /// The first turn of a fresh native session starts before the session is stamped, so the stamp falls inside the turn.
  /// The turn's marker counts while the turn still runs and after it ends: the next turn does not repeat the body.
  #[tokio::test]
  async fn a_first_turn_that_stamps_the_native_session_keeps_its_markers_while_it_runs_and_after_it_ends()
   {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        charliebot_web_reply::register(hooks)
      },
    );
    write_skill(
      &checkout,
      "lantern-ledger",
      "Keeps the synthetic entries dated",
      "Record each entry the day it lands.",
    );
    let created = test_fixtures::manager_session(
      &features,
      "window-first-turn",
      "fable",
      None,
      "claude-window-first",
    )
    .await;
    let stamp = UtcDateTime::parse("2000-01-01T00:00:24Z").unwrap();
    features
      .store
      .persist_cc_session_id_at(&created.id, "claude-window-native", None, stamp)
      .await
      .unwrap();
    let session = features.store.get_session(&created.id).await.unwrap().unwrap();
    let run_id = "first-turn-run";
    let launch = "Initial launch text\n\n<!-- on-demand-context: skill:lantern-ledger=full -->\n";

    write_turn_run(&features, &session.id, run_id, None, launch, None);
    let during = crate::on_demand_context::select_for_turn(
      &features,
      &session,
      "Please use lantern-ledger again.",
      false,
    )
    .unwrap();
    assert!(!during.text.contains("Record each entry the day it lands."), "{}", during.text);

    write_turn_run(&features, &session.id, run_id, Some("2000-01-01T00:00:25Z"), launch, None);
    let next = crate::on_demand_context::select_for_turn(
      &features,
      &session,
      "Please use lantern-ledger next.",
      false,
    )
    .unwrap();
    assert!(next.text.is_empty(), "{}", next.text);
  }

  /// A resumed first turn can end before the stamp that its result writes. Its run names the stamped native session, so
  /// its marker still counts for the next turn; a run that names no session and ended before the stamp does not.
  #[tokio::test]
  async fn a_resumed_first_turn_that_ends_before_its_stamp_keeps_its_markers_when_it_names_the_session()
   {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        charliebot_web_reply::register(hooks)
      },
    );
    write_skill(
      &checkout,
      "lantern-ledger",
      "Keeps the synthetic entries dated",
      "Record each entry the day it lands.",
    );
    let created = test_fixtures::manager_session(
      &features,
      "window-resumed-turn",
      "fable",
      None,
      "claude-window-resumed",
    )
    .await;
    let stamp = UtcDateTime::parse("2000-01-01T00:00:24Z").unwrap();
    features
      .store
      .persist_cc_session_id_at(&created.id, "claude-window-current", None, stamp)
      .await
      .unwrap();
    let session = features.store.get_session(&created.id).await.unwrap().unwrap();
    let launch = "Initial launch text\n\n<!-- on-demand-context: skill:lantern-ledger=full -->\n";
    let ended = Some("2000-01-01T00:00:20Z");

    write_turn_run(
      &features,
      &session.id,
      "resumed-turn",
      ended,
      launch,
      Some("claude-window-current"),
    );
    let named = crate::on_demand_context::select_for_turn(
      &features,
      &session,
      "Please use lantern-ledger next.",
      false,
    )
    .unwrap();
    assert!(named.text.is_empty(), "{}", named.text);

    write_turn_run(&features, &session.id, "resumed-turn", ended, launch, None);
    let unnamed = crate::on_demand_context::select_for_turn(
      &features,
      &session,
      "Please use lantern-ledger next.",
      false,
    )
    .unwrap();
    assert!(unnamed.text.contains("Record each entry the day it lands."), "{}", unnamed.text);
  }

  #[tokio::test]
  async fn a_midturn_pointer_stays_unread_and_a_refused_offer_records_no_marker() {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = test_fixtures::features_with(
      &checkout,
      &checkout,
      &test_fixtures::claude_config(None),
      |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks)?;
        charliebot_web_reply::register(hooks)
      },
    );
    // Larger than the single-item inline cap, so the skill is delivered as an outline and a path: a pointer.
    write_skill(
      &checkout,
      "big-ledger",
      "Keeps the big synthetic ledger",
      &"Record each entry.\n".repeat(300),
    );
    write_skill(
      &checkout,
      "lantern-audit",
      "Audits the synthetic entries",
      "Check each audit line.",
    );
    let parent = test_fixtures::manager_session(
      &features,
      "midturn-pointer",
      "fable",
      None,
      "claude-midturn-pointer",
    )
    .await;
    let run_id = "11111111-2222-3333-4444-555555555555";
    let run = claimed_run(&features, &parent.id, run_id);
    let (recorded, state) = bind_gated_run(&features, home.path(), run_id).await;
    let launch_path = features
      .store
      .run_dir(&parent.id, run_id)
      .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME);

    let follow_up = "Please update the big-ledger entry.";
    let first = offer(&features, &parent, &run, &[user_message("first", follow_up)]).await.unwrap();
    assert_eq!(first, ["first"]);
    assert!(!received_texts(&recorded)[0].contains("Record each entry."));
    let launch = std::fs::read_to_string(&launch_path).unwrap();
    assert!(launch.ends_with("<!-- on-demand-context: skill:big-ledger=pointer -->\n"), "{launch}");

    // After the result the run refuses input: the late follow-up's block is not delivered, so no marker records it.
    state.observe(&json!({"type": "result"})).unwrap();
    state.settle_turn().await.unwrap();
    let late =
      offer(&features, &parent, &run, &[user_message("late", "Please check lantern-audit too.")])
        .await
        .unwrap();
    assert!(late.is_empty());
    assert_eq!(std::fs::read_to_string(&launch_path).unwrap(), launch);
    claude_midturn::release_run(run_id);
  }

  fn user_event_ref(message_id: &str) -> ChatEvent {
    ChatEvent::from(
      json!({"id": message_id, "type": event_types::USER, "content": "Please change the answer."}),
    )
  }
}

#[cfg(test)]
mod reattach_tests;
