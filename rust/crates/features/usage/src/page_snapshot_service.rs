//! The `usage_page_snapshot` service: the server's start runs `page_snapshot::refresh` once.

use charliebot_services::hooks::{Phase, Service, ServiceContext};
use futures_util::future::BoxFuture;
use std::thread::Builder;

use crate::capture::host_name;
use crate::ledger::default_ledger_path;
use crate::page_snapshot;

/// The service that refreshes the stored snapshot once at server start. It runs on its own thread, so it delays neither
/// readiness nor shutdown; a process that ends while it runs leaves the ledger as its last commit.
pub(crate) struct PageSnapshotRefresh;

impl Service for PageSnapshotRefresh {
  fn name(&self) -> &'static str {
    "usage_page_snapshot"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let config = ctx.features.config.get()?;
      Builder::new().name("usage-page-snapshot".to_string()).spawn(move || {
        let refreshed = host_name().and_then(|host| {
          page_snapshot::refresh(&default_ledger_path(&config.charliebot_home), &host)
        });
        if let Err(error) = refreshed {
          tracing::error!(error = %format!("{error:#}"), "usage_page_snapshot_failed");
        }
      })?;
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }
}
