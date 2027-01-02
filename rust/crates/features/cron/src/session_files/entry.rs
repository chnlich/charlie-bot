//! The move's registration: the `session_files` config section and its scheduled handler.

use std::sync::Arc;
use std::thread::Builder;

use charliebot_core::deadline::SystemClock;
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use chrono::Utc;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use super::{config, mover};

/// The name a task's `handler` key uses for the move. It is not a default task.
const HANDLER_NAME: &str = "session_files";

/// `register`: the `session_files` config section and the scheduled handler `session_files`.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.config_section(config::section())?;
  registry.scheduled_handler(HANDLER_NAME, run_handler)
}

fn run_handler(
  context: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let cfg = context.config.get()?;
    // A thread of its own, so the lowered I/O priority does not stay on a pooled thread.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    Builder::new().name("session-files".to_string()).spawn(move || {
      // The receiver is gone only when the server stops.
      let _ = sender.send(mover::run(&cfg, Utc::now(), Arc::new(SystemClock)));
    })?;
    receiver.await?
  }
  .boxed()
}
