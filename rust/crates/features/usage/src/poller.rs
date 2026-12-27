//! The `ext_usage` service: the
//! poll loop runs for the server's lifetime, and the server's own config, registry and store feed each round.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use charliebot_core::config::source::host_config_file_name;
use charliebot_core::home::quota_readings_path;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_names;
use charliebot_services::service_task::cancel_and_wait;
use charliebot_services::usage::{POLL_ERROR_EVENT, QuotaAccount};
use charliebot_store::SIDEBAR_CHANNEL;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;

use crate::ext_usage::{PollHost, Resumed, panel_handle, poll_loop, resume};
use crate::quota_store;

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
      let cfg = ctx
        .features
        .config
        .get()
        .with_context(|| format!("loading {} for the quota panel", host_config_file_name()))?;
      let readings_path = quota_readings_path(&cfg.charliebot_home);
      let host = Arc::new(ServerHost { features: ctx.features, readings_path });
      // The stored readings are in the panel before this returns, and so before the port opens. A file that cannot be
      // read is logged and left for the next write to replace.
      let panel = panel_handle();
      let resumed = match quota_store::open(&host.readings_path) {
        Ok(Some(stored)) => resume(&panel, host.as_ref(), stored),
        Ok(None) => Resumed::fresh(),
        Err(error) => {
          tracing::error!(error = %format!("{error:#}"), "{}", POLL_ERROR_EVENT);
          Resumed::fresh()
        }
      };
      *self.task.lock().expect("the poller task lock is never poisoned") =
        Some(tokio::spawn(poll_loop(panel, host, resumed)));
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

/// The loop's host in the server: the accounts of the live config, the server clock, the sidebar channel and the
/// stored readings.
struct ServerHost {
  features: Arc<FeatureContext>,
  readings_path: PathBuf,
}

impl PollHost for ServerHost {
  fn quota_accounts(&self) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let cfg = self
      .features
      .config
      .get()
      .with_context(|| format!("loading {} for the quota panel", host_config_file_name()))?;
    self.features.hooks.quota_accounts(&cfg)
  }

  fn now(&self) -> UtcDateTime {
    UtcDateTime::now()
  }

  fn broadcast_sidebar(&self, frame: Value) -> BoxFuture<'_, anyhow::Result<()>> {
    Box::pin(async move {
      self.features.store.broadcast(SIDEBAR_CHANNEL, frame).await?;
      Ok(())
    })
  }

  fn store_readings(&self, readings: &Map<String, Value>) -> anyhow::Result<()> {
    quota_store::save(&self.readings_path, readings)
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
