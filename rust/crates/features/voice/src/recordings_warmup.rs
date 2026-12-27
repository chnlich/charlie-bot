//! Server-start read-ahead for the recent recordings list.
//!
//! [`ListWarmup`] runs one full-length [`crate::recordings::list_recordings`] on a detached thread at [`Phase::Ready`],
//! building the session index and filling the WAV facts cache ahead of the first request.

use std::thread::Builder;

use charliebot_services::hooks::{Phase, Service, ServiceContext};
use futures_util::future::BoxFuture;

use crate::recordings::{MAX_LIST_LIMIT, list_recordings};

/// The server-start read-ahead of the list: one full-length list on its own thread, which builds the session index
/// and fills the WAV facts cache. The thread is detached, so neither the start nor the stop waits for the disk.
pub(crate) struct ListWarmup;

impl Service for ListWarmup {
  fn name(&self) -> &'static str {
    "voice_recordings_warmup"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let cfg = ctx.features.config.get()?;
      Builder::new().name("voice-list-warmup".to_string()).spawn(move || {
        if let Err(error) = list_recordings(&cfg, MAX_LIST_LIMIT) {
          tracing::warn!(error = %error, "voice_recordings_warmup_failed");
        }
      })?;
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }
}
