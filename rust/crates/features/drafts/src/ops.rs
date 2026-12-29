//! The drafts service that the registry hands to the features that draft. Each call runs the package's own
//! registration, send and platform functions.

use std::path::Path;
use std::sync::Arc;

use charliebot_services::draft::{DraftPlatform, NewDraft, Origin, SendOutcome};
use charliebot_services::{DraftOps, FeatureContext, Late};
use charliebot_tasks::task_runtime::TaskRuntime;
use futures_util::future::BoxFuture;

use crate::page_close;
use crate::registration::register_draft;
use crate::send::{platform, send_draft};

/// The drafts service. The task runtime is read at each send, because the package registers before the runtime is
/// built.
pub struct DraftsOps {
  pub(crate) tasks: Late<TaskRuntime>,
}

impl DraftOps for DraftsOps {
  fn register<'a>(
    &'a self,
    features: &'a FeatureContext,
    draft: NewDraft,
  ) -> BoxFuture<'a, anyhow::Result<String>> {
    Box::pin(async move {
      register_draft(features, draft).await.map_err(|error| anyhow::anyhow!("{error:?}"))
    })
  }

  fn send<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
    draft_id: &'a str,
    origin: Origin<'a>,
  ) -> BoxFuture<'a, anyhow::Result<SendOutcome>> {
    Box::pin(async move {
      let tasks = self.tasks.get();
      send_draft(features, &tasks.dispatch, &tasks.pool, session_id, draft_id, origin)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))
    })
  }

  fn page_is_settled<'a>(
    &'a self,
    features: &'a FeatureContext,
    page: &'a Path,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(page_close::page_is_settled(features, page))
  }

  fn platform(
    &self,
    features: &FeatureContext,
    name: &str,
  ) -> anyhow::Result<Arc<dyn DraftPlatform>> {
    platform(features, name).map_err(|error| anyhow::anyhow!("{error:?}"))
  }
}
