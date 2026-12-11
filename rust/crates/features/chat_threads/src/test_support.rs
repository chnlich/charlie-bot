//! Test fixtures shared by platform feature crates.

use std::sync::Arc;
use std::time::Duration;

use charliebot_core::event_types;
use charliebot_registry::FeatureContext;
use charliebot_store::{ChatEvent, StoreResult};
use charliebot_tasks::completion::TaskCompletion;
use charliebot_tasks::dispatch::{DispatchExecutor, Dispatcher};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

/// Stores `summon` in the session and writes the record of the round that claimed it, as a summon's round leaves it. The
/// reply gate lists a stored input that no round has claimed as unread, so a fixture's summon is claimed the same way.
/// Returns the stored event, with its id and timestamp.
pub async fn store_claimed_summon(features: &FeatureContext, session_id: &str, summon: Value, run_id: &str) -> Value {
  let stored = features.store.append_chat_event(session_id, summon).await.expect("the summon appends").to_value();
  let input = stored["id"].as_str().expect("an appended event carries its id");
  let run_path = features.store.run_metadata_path(session_id, run_id);
  std::fs::create_dir_all(run_path.parent().expect("a run directory")).expect("the run directory");
  let run = json!({
    "id": run_id,
    "session_id": session_id,
    "kind": "manager_turn",
    (event_types::INPUT_EVENT_IDS): [input],
    "started_at": stored["timestamp"],
  });
  std::fs::write(&run_path, run.to_string()).expect("the run record");
  stored
}

struct NoopExecutor;

impl DispatchExecutor for NoopExecutor {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async { Ok(None) })
  }
}

/// Install the dispatcher a platform test home needs without launching agent processes.
pub fn install_test_dispatcher(features: &Arc<FeatureContext>) {
  features.startup.insert(TaskCompletion::new(Arc::clone(features))).expect("the completion owner inserts once");
  let completion = features.startup.require::<TaskCompletion>().expect("the completion is in startup");
  let sequence: Arc<dyn charliebot_registry::sequence::SequenceCompletion> = completion.clone();
  let run: Arc<dyn charliebot_tasks::dispatch::RunFinishedCompletion> = completion;
  let dispatcher = Dispatcher::new(Arc::clone(&features.store), Arc::clone(features), sequence, run);
  dispatcher.set_executor(Some(Arc::new(NoopExecutor)));
  features.startup.insert(dispatcher).expect("the task dispatcher inserts once");
}

/// Restores the production keyed-post retry delays when dropped (`post_with_retry`).
pub struct KeyedPostRetryDelays;

impl Drop for KeyedPostRetryDelays {
  fn drop(&mut self) {
    crate::thread_entry::clear_keyed_post_retry_delays();
  }
}

/// Replaces the keyed-post retry delays `[1 s, 4 s]` with `delays` until the guard drops, so a test
/// waits out a retry over a real loopback peer without real seconds.
pub fn keyed_post_retry_delays_for_test(delays: [Duration; 2]) -> KeyedPostRetryDelays {
  crate::thread_entry::install_keyed_post_retry_delays(delays);
  KeyedPostRetryDelays
}
