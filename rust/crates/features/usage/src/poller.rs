//! The `ext_usage` service: the
//! poll loop runs for the server's lifetime, and the server's own config, registry and store feed each round.

use std::sync::{Arc, Mutex};

use anyhow::Context;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_names;
use charliebot_services::service_task::cancel_and_wait;
use charliebot_services::usage::QuotaAccount;
use charliebot_store::SIDEBAR_CHANNEL;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::ext_usage::{PollHost, panel_handle, poll_loop};

/// The service's one loop task. Starting creates it, and stopping cancels and drains it.
#[derive(Default)]
pub struct ExtUsagePoller {
  task: Mutex<Option<JoinHandle<()>>>,
}

impl Service for ExtUsagePoller {
  fn name(&self) -> &'static str {
    service_names::EXT_USAGE
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let host: Arc<dyn PollHost> = Arc::new(ServerHost(ctx.features));
      *self.task.lock().expect("the poller task lock is never poisoned") =
        Some(tokio::spawn(poll_loop(panel_handle(), host)));
      tracing::info!("ext_usage_poller_started");
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = self.task.lock().expect("the poller task lock is never poisoned").take();
      let Some(task) = task else {
        return Ok(());
      };
      cancel_and_wait(task).await?;
      tracing::info!("ext_usage_poller_stopped");
      Ok(())
    })
  }
}

/// The loop's host in the server: the accounts of the live config, the server clock, and the sidebar channel.
struct ServerHost(Arc<FeatureContext>);

impl PollHost for ServerHost {
  fn quota_accounts(&self) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let cfg = self.0.config.get().context("loading config.yaml for the quota panel")?;
    self.0.hooks.quota_accounts(&cfg)
  }

  fn now(&self) -> UtcDateTime {
    UtcDateTime::now()
  }

  fn broadcast_sidebar(&self, frame: Value) -> BoxFuture<'_, anyhow::Result<()>> {
    Box::pin(async move {
      self.0.store.broadcast(SIDEBAR_CHANNEL, frame).await?;
      Ok(())
    })
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_services::RuntimeHooks;
  use charliebot_services::test_home::features_over;
  use futures_util::FutureExt;

  use super::*;

  fn feature_context(home: &Path) -> Arc<FeatureContext> {
    features_over(home, Arc::new(RuntimeHooks::new()))
  }

  #[tokio::test]
  async fn stop_without_start_returns_at_once() {
    ExtUsagePoller::default().stop().await.unwrap();
  }

  #[tokio::test(start_paused = true)]
  async fn start_spawns_the_loop_and_stop_cancels_and_waits_for_it() {
    let home = tempfile::tempdir().unwrap();
    let poller = ExtUsagePoller::default();
    let context = ServiceContext {
      features: feature_context(home.path()),
      recovery_done: futures_util::future::ready(()).boxed().shared(),
    };

    poller.start(context).await.unwrap();
    tokio::task::yield_now().await;

    assert!(poller.task.lock().unwrap().as_ref().is_some_and(|task| !task.is_finished()));
    poller.stop().await.unwrap();
    assert!(poller.task.lock().unwrap().is_none());
  }
}
