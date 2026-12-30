//! The chat page's shared tail, compressed after a server start.
//!
//! The page memo finds the tail in the bytes two page bodies end with in common. This step renders two chat pages and
//! compresses their tail. A brotli request never compresses it: until this step has run, the page compresses whole.
//! The step waits with the start's other background reads, so its compression does not slow the first session list.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::Request;
use charliebot_session_api::page_phases::PagePhases;
use charliebot_session_api::shell_config;
use tokio::runtime::Handle;

use super::chat_page;
use crate::routes::page_memos::build_brotli_tail;
use crate::state::AppState;

/// Spawns the step.
pub(crate) fn spawn_chat_page_tail(state: Arc<AppState>) {
  tokio::spawn(async move {
    if !state.features.services.wait_deferred_reads().await {
      return;
    }
    let rendered = tokio::task::spawn_blocking(move || build_tail(&state))
      .await
      .expect("building the tail does not panic");
    if let Err(error) = rendered {
      tracing::error!(error, "chat_page_tail_failed");
    }
  });
}

/// Renders two chat pages that differ, the first row's session and the shell, then compresses the tail they share.
fn build_tail(state: &Arc<AppState>) -> Result<(), String> {
  let cfg = state.config().map_err(|error| error.to_string())?;
  let shell_config = shell_config::shell_config(&state.features)?;
  let (request, ()) =
    Request::builder().uri("/").body(()).expect("the request builds").into_parts();
  // An empty session name is the shell's.
  let [first, second] = [None, Some(String::new())].map(|session| {
    let phases = &mut PagePhases::default();
    let page = chat_page(state, &request, Arc::clone(&cfg), &shell_config, session, phases)
      .map_err(|failure| format!("{}: {}", failure.kind, failure.detail))?;
    Handle::current()
      .block_on(to_bytes(page.into_body(), usize::MAX))
      .map_err(|error| error.to_string())
  });
  build_brotli_tail("index.html", &first?, &second?);
  Ok(())
}
